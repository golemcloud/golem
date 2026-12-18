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

// The executor's invocation reads: `GetInvocation`, `ListInvocations` and `LookupInvocations`.

use crate::Tracing;

use anyhow::anyhow;
use golem_api_grpc::proto::golem::worker::Cursor;
use golem_api_grpc::proto::golem::worker::invocation_session_result;
use golem_api_grpc::proto::golem::worker::v1::worker_execution_error;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation as Operation, InvocationHandleRequest, InvocationHandleSuccess,
    InvocationKind, InvocationLifecycleState, InvocationSummary, ListInvocationsRequest,
    invocation_handle_response as response, invocation_handle_success as success,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::caller::{Caller, ClaimVisibility, Principal, PublicCaller};
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::{ComponentDto, ComponentId};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{FinishedResult, OplogEntry, OplogPayload, PayloadId};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, AgentStatus, IdempotencyKey, InvocationId,
    OwnedAgentId, PromiseId,
};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{
    CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, assert_pending_for, poll_until,
    schema_value, within,
};
use golem_worker_executor::services::direct_invocation_auth::{
    DirectInvocationAuthService, EnvironmentOwnerAccountId,
};
use golem_worker_executor::services::rpc::RpcError;
use golem_worker_executor::worker::CancelInvocationOutcome;
use golem_worker_executor::worker::invocations::InvocationState;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, callers, start, start_with_overrides,
};
use jiff::{SignedDuration, Timestamp};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);

/// How far ahead the tests schedule an invocation that must not run while the test runs.
const SCHEDULED_LATER: SignedDuration = SignedDuration::from_hours(1);

/// How long a test checks that a handle operation keeps waiting for a scheduled invocation.
const HANDLE_PENDING_WINDOW: Duration = Duration::from_millis(200);

/// How long a test checks that an await keeps waiting for a suspended, interrupted or scheduled
/// invocation.
const AWAIT_PENDING_WINDOW: Duration = Duration::from_millis(300);

/// How often the result-outage test reads the state of its invocation.
const INVOCATION_STATE_POLL_INTERVAL: Duration = Duration::from_millis(20);

fn id_of(summary: &InvocationSummary) -> InvocationId {
    summary.invocation_id.unwrap().into()
}

fn state_of(summary: &InvocationSummary) -> InvocationLifecycleState {
    InvocationLifecycleState::try_from(summary.state).unwrap()
}

mod authority_surfaces;
mod deleted_handle_authority;
mod deleting_handle_authority;
mod lifecycle_boundaries;
mod scoped_retries;

/// Grants the management permissions of invocation handles while its flag is set, and denies
/// every check otherwise.
pub struct HandleManagementAuth(Arc<AtomicBool>);

impl HandleManagementAuth {
    /// Grants the permissions while `management` is set.
    pub fn new(management: Arc<AtomicBool>) -> Self {
        Self(management)
    }
}

#[async_trait::async_trait]
impl DirectInvocationAuthService for HandleManagementAuth {
    async fn check(
        &self,
        account: AccountId,
        _: &OwnedAgentId,
        _: ComponentId,
        _: Option<AgentTypeName>,
        _: AgentVerb,
        _: AgentResourcePattern,
        _: &AuthCtx,
    ) -> Result<EnvironmentOwnerAccountId, RpcError> {
        if self.0.load(Ordering::SeqCst) {
            Ok(EnvironmentOwnerAccountId(account))
        } else {
            Err(RpcError::Denied {
                details: "no management permission".to_string(),
            })
        }
    }
}

/// The principal that the executor gives the current incarnation of `agent` as a caller: the
/// pair of its address and fingerprint, which is what a starter check compares. An agent that
/// does not exist gets the principal of no incarnation.
async fn agent_principal(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<Principal> {
    let fingerprint = match executor.get_worker_metadata_opt(agent).await? {
        Some(metadata) => metadata.fingerprint,
        None => AgentFingerprint(uuid::Uuid::nil()),
    };
    Ok(callers::agent_in(
        agent.agent_id,
        AgentTypeName("caller".to_string()),
        fingerprint,
        agent.environment_id,
    )
    .immediate)
}

/// Sends `operation` on the handle of invocation `key` of `target`, as `caller` with `auth`.
pub(super) async fn handle_request(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    caller: &Caller,
    key: InvocationId,
    operation: Operation,
    auth: &AuthCtx,
) -> anyhow::Result<response::Result> {
    Ok(executor
        .client
        .clone()
        .invocation_handle(InvocationHandleRequest {
            ancestors: Default::default(),
            agent_id: Some(target.agent_id.into()),
            environment_id: Some(target.environment_id.into()),
            invocation_id: Some(key.0.into()),
            caller: Some(caller.clone().into()),
            auth_ctx: Some(auth.clone().into()),
            operation: operation as i32,
            known_contract_digests: Vec::new(),
        })
        .await?
        .into_inner()
        .result
        .expect("a handle operation result"))
}

/// Sends `operation` on the handle of invocation `key` of `target`, as the system on behalf of
/// the current incarnation of the agent `caller` in the target's environment.
pub async fn handle_operation(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    caller: &AgentId,
    key: InvocationId,
    operation: Operation,
) -> anyhow::Result<response::Result> {
    let caller =
        agent_principal(executor, &OwnedAgentId::new(target.environment_id, caller)).await?;
    handle_request(
        executor,
        target,
        &Caller::entry(caller),
        key,
        operation,
        &AuthCtx::System,
    )
    .await
}

/// The worker error of a failed handle operation.
pub(super) fn handle_error(result: &response::Result) -> Option<WorkerExecutorError> {
    match result {
        response::Result::Failure(error) => WorkerExecutorError::try_from(error.clone()).ok(),
        response::Result::Success(_) => None,
    }
}

/// The invocation result that an await answered with. A tool value gets its schema back from the
/// contract in the answer.
pub fn awaited_result(
    answer: Option<success::Result>,
) -> anyhow::Result<golem_api_grpc::proto::golem::worker::InvocationSessionResult> {
    use anyhow::Context;
    use golem_common::model::oplog::types::SerializableToolInvocationResult;
    use golem_common::model::oplog::{PublicExternalToolResult, ToolResultContract};
    use golem_common::schema::TypedSchemaValue;

    let answer = match answer {
        Some(success::Result::Output(output)) => return Ok(output),
        Some(success::Result::ToolSuccess(answer)) => answer,
        other => anyhow::bail!("expected an awaited result: {other:?}"),
    };
    let result = match answer.value {
        None => None,
        Some(sent) => {
            let contract: ToolResultContract = golem_common::serialization::deserialize(
                &sent.contract.context("the answer holds no contract")?,
            )
            .map_err(anyhow::Error::msg)?;
            Some(Box::new(TypedSchemaValue::new(
                contract.result.context("the contract declares no result")?,
                sent.value
                    .context("the answer holds no value")?
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            )))
        }
    };
    let result = PublicExternalToolResult::Success(SerializableToolInvocationResult { result });
    Ok(
        golem_api_grpc::proto::golem::worker::InvocationSessionResult {
            result: Some(invocation_session_result::Result::ToolResult(
                result.try_into().map_err(anyhow::Error::msg)?,
            )),
            ..answer
                .invocation
                .context("the answer names no invocation")?
        },
    )
}

/// The answer of a successful handle operation.
pub(super) fn handle_success(result: &response::Result) -> Option<&success::Result> {
    match result {
        response::Result::Success(value) => value.result.as_ref(),
        response::Result::Failure(_) => None,
    }
}

pub(super) fn handle_management(management: &Arc<AtomicBool>) -> TestExecutorOverrides {
    let management = management.clone();
    TestExecutorOverrides {
        create_direct_invocation_auth: Some(Arc::new(move || {
            Arc::new(HandleManagementAuth::new(management.clone()))
        })),
        ..Default::default()
    }
}

/// A stored `agent_rpc_rust` component with a `ScheduledInvocationServer` target, the
/// `ScheduledInvocationClient` that starts its invocations and, when the test needs one, another
/// `ScheduledInvocationClient`. The target has answered one `get_global_value` call.
pub(super) struct ScheduledAgents {
    pub component: ComponentDto,
    pub server: ParsedAgentKey,
    pub target: OwnedAgentId,
    pub starter: OwnedAgentId,
    pub other: Option<OwnedAgentId>,
}

/// Stores the component, starts the target `server`, the `starter` and the `other` client, in
/// that order, and calls `get_global_value` on the target.
pub(super) async fn scheduled_agents(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    fixture: &PrecompiledComponent,
    server: &str,
    starter: &str,
    other: Option<&str>,
) -> anyhow::Result<ScheduledAgents> {
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", server);
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let starter = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", starter),
        )
        .await?;
    let other = match other {
        Some(other) => Some(
            executor
                .start_agent(
                    &component.id,
                    agent_key!("ScheduledInvocationClient", other),
                )
                .await?,
        ),
        None => None,
    };
    executor
        .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
        .await?;
    Ok(ScheduledAgents {
        component,
        server,
        target,
        starter,
        other,
    })
}

/// Schedules `inc_global_by(amount)` on `target` an hour from now, as `starter`'s call.
pub(super) async fn schedule_from(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    starter: &OwnedAgentId,
    amount: u64,
) -> anyhow::Result<InvocationId> {
    let fingerprint = executor.get_worker_metadata(starter).await?.fingerprint;
    let key = InvocationId(uuid::Uuid::new_v4());
    executor
        .active_agent(target)
        .await
        .expect("the target is resident")
        .primary()
        .schedule_invocation(
            AgentInvocation::AgentMethod {
                ancestors: Default::default(),
                idempotency_key: key,
                method_name: "inc_global_by".to_string(),
                input: data_value!(amount).into_parts().1.try_into().unwrap(),
                allow_streams: false,
                invocation_context: InvocationContextStack::fresh(),
                parent_invocation: None,
                caller: callers::agent_in(
                    starter.agent_id,
                    AgentTypeName("ScheduledInvocationClient".to_string()),
                    fingerprint,
                    starter.environment_id,
                ),
                scope_card: None,
                authority: None,
            },
            Timestamp::now() + SCHEDULED_LATER,
        )
        .await?;
    Ok(key)
}

/// The payload ID of the request of invocation `key`, when its `PendingAgentInvocation` stores
/// the request outside the oplog.
pub(super) fn external_request_payload_of(
    oplog: &[OplogEntry],
    key: InvocationId,
) -> Option<PayloadId> {
    oplog.iter().find_map(|entry| match entry {
        OplogEntry::PendingAgentInvocation {
            invocation_id,
            payload: OplogPayload::External { payload_id, .. },
            ..
        } if *invocation_id == key => Some(payload_id.clone()),
        _ => None,
    })
}

/// The payload ID of the result of invocation `key`, when its `AgentInvocationFinished` stores
/// the result outside the oplog.
fn external_result_payload_of(oplog: &[OplogEntry], key: InvocationId) -> Option<PayloadId> {
    oplog.iter().find_map(|entry| match entry {
        OplogEntry::AgentInvocationFinished {
            invocation_id,
            result: FinishedResult::Payload(OplogPayload::External { payload_id, .. }),
            ..
        } if *invocation_id == key => Some(payload_id.clone()),
        _ => None,
    })
}

/// A denial is exactly `PermissionDenied`.
pub(super) fn is_denied(result: &response::Result) -> bool {
    matches!(
        handle_error(result),
        Some(WorkerExecutorError::PermissionDenied { .. })
    )
}

/// The retryable failure of a caller whose authority could not be established, which names
/// neither the invocation, its owner nor the cause.
pub(super) fn is_unestablished_authority(result: &response::Result) -> bool {
    matches!(
        handle_error(result),
        Some(WorkerExecutorError::Runtime { details })
            if details.contains("authority over the invocation could not be established")
    )
}

/// A routing failure that sends the caller to the owner's new executor.
pub(super) fn is_reroute(result: &response::Result) -> bool {
    matches!(
        handle_error(result),
        Some(WorkerExecutorError::ShardingNotReady | WorkerExecutorError::InvalidShardId { .. })
    )
}

pub(super) fn assert_denied(result: response::Result) {
    assert!(
        is_denied(&result),
        "expected permission denied, got {result:?}"
    );
}

pub(super) fn assert_success(result: response::Result, expected: success::Result) {
    assert!(
        handle_success(&result) == Some(&expected),
        "expected {expected:?}, got {result:?}"
    );
}

#[test]
#[timeout("4m")]
async fn invocation_handles_observe_schedules_and_authorize_the_persisted_starter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let management = Arc::new(AtomicBool::new(false));
    let executor = start_with_overrides(deps, &context, handle_management(&management)).await?;
    let ScheduledAgents {
        component,
        server,
        target,
        starter: owner,
        other,
    } = scheduled_agents(
        &executor,
        &context,
        fixture,
        "handle-observer",
        "handle-owner",
        Some("handle-other"),
    )
    .await?;
    let other = other.expect("the other client is started");
    let key = schedule_from(&executor, &target, &owner, 17).await?;

    assert_eq!(
        handle_operation(&executor, &target, &owner.agent_id, key, Operation::Status).await?,
        response::Result::Success(InvocationHandleSuccess {
            result: Some(success::Result::Status(
                InvocationLifecycleState::Scheduled as i32
            )),
        })
    );
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert!(
            is_denied(
                &handle_operation(&executor, &target, &other.agent_id, key, operation).await?
            ),
            "an unrelated ID holder must be denied"
        );
    }

    // Poll the observer before cancellation. It must neither run the future entry nor return
    // a pending invocation as not-found. Cancelling a second observer only detaches that read.
    let observing = handle_operation(&executor, &target, &owner.agent_id, key, Operation::Await);
    tokio::pin!(observing);
    assert_pending_for(
        &mut observing,
        HANDLE_PENDING_WINDOW,
        "the starter's await of the scheduled invocation",
    )
    .await;
    {
        let detached = handle_operation(&executor, &target, &owner.agent_id, key, Operation::Await);
        tokio::pin!(detached);
        assert_pending_for(
            &mut detached,
            HANDLE_PENDING_WINDOW,
            "a second await of the scheduled invocation",
        )
        .await;
    }
    let value = executor
        .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, 0, "observation must not execute future work");
    assert!(matches!(
        handle_success(
            &handle_operation(&executor, &target, &owner.agent_id, key, Operation::Cancel).await?
        ),
        Some(success::Result::Cancelled(true))
    ));
    assert!(matches!(
        handle_success(&observing.await?),
        Some(success::Result::InvocationFailure(_))
    ));
    assert!(matches!(
        handle_success(
            &handle_operation(&executor, &target, &owner.agent_id, key, Operation::Cancel).await?
        ),
        Some(success::Result::Cancelled(false))
    ));

    management.store(true, Ordering::SeqCst);
    assert_eq!(
        handle_success(
            &handle_operation(&executor, &target, &other.agent_id, key, Operation::Status).await?
        ),
        Some(&success::Result::Status(
            InvocationLifecycleState::Cancelled as i32
        ))
    );
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert!(matches!(
            handle_success(
                &handle_operation(
                    &executor,
                    &target,
                    &owner.agent_id,
                    InvocationId(uuid::Uuid::new_v4()),
                    operation
                )
                .await?
            ),
            Some(success::Result::NotFound(_))
        ));
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}

/// A starter's await that is waiting when its target is deleted ends as not found. An
/// authorized operation on the invocation finds nothing on the target's successor, which never
/// runs it.
#[test]
#[timeout("4m")]
async fn an_owners_wait_ends_as_not_found_when_its_target_is_deleted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let management = Arc::new(AtomicBool::new(true));
    let executor = start_with_overrides(deps, &context, handle_management(&management)).await?;
    let ScheduledAgents {
        component,
        server,
        target,
        starter: owner,
        ..
    } = scheduled_agents(
        &executor,
        &context,
        fixture,
        "handle-observer",
        "handle-owner",
        None,
    )
    .await?;
    let deleted_key = schedule_from(&executor, &target, &owner, 31).await?;
    let deleted_wait = handle_operation(
        &executor,
        &target,
        &owner.agent_id,
        deleted_key,
        Operation::Await,
    );
    tokio::pin!(deleted_wait);
    assert_pending_for(
        &mut deleted_wait,
        HANDLE_PENDING_WINDOW,
        "the starter's await of the scheduled invocation",
    )
    .await;

    executor.delete_worker(&target).await?;
    let deleted = within(
        GATE_TIMEOUT,
        "the await to end after the owner's deletion",
        deleted_wait,
    )
    .await??;
    assert!(
        matches!(handle_success(&deleted), Some(success::Result::NotFound(_))),
        "a wait that the owner's deletion ends answers the starter not found: {deleted:?}"
    );
    assert!(executor.get_worker_metadata(&target).await.is_err());
    executor.start_agent(&component.id, server.clone()).await?;
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        assert!(matches!(
            handle_success(
                &handle_operation(&executor, &target, &owner.agent_id, deleted_key, operation)
                    .await?
            ),
            Some(success::Result::NotFound(_))
        ));
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn invocation_handle_wait_does_not_resume_an_interrupted_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| {
                Arc::new(HandleManagementAuth::new(Arc::new(AtomicBool::new(true))))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("RpcBlockingCounter", "interrupted-handle-observer");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let promise = executor
        .invoke_and_await_agent(&component, &agent, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let request_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &request_key,
            "inc_after_promise",
            data_value!(promise.clone()),
        )
        .await?;
    executor
        .wait_for_status(&target, AgentStatus::Suspended, CALL_TIMEOUT)
        .await?;
    let entries = executor
        .lookup_invocations(
            &target.agent_id,
            target.environment_id,
            &request_key,
            Some("inc_after_promise"),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(entries.len(), 1);
    let key = id_of(&entries[0]);
    assert_eq!(state_of(&entries[0]), InvocationLifecycleState::Waiting);
    // A waiting invocation has started, so a cancel records a request and answers `true`.
    assert!(matches!(
        handle_success(
            &handle_operation(&executor, &target, &target.agent_id, key, Operation::Cancel).await?
        ),
        Some(success::Result::Cancelled(true))
    ));
    executor.interrupt(&target).await?;
    executor
        .wait_for_status(&target, AgentStatus::Interrupted, CALL_TIMEOUT)
        .await?;
    let loads = executor.instance_load_count(&target.agent_id);
    let observing = handle_operation(&executor, &target, &target.agent_id, key, Operation::Await);
    tokio::pin!(observing);
    assert_pending_for(
        &mut observing,
        AWAIT_PENDING_WINDOW,
        "an interrupted invocation is still accepted, not a recorded failure",
    )
    .await;
    assert_eq!(
        executor.get_worker_metadata(&target).await?.status,
        AgentStatus::Interrupted
    );
    assert_eq!(executor.instance_load_count(&target.agent_id), loads);
    // Normal promise completion, not the observation, is what resumes the target.
    executor
        .complete_promise(&target.environment_id, &promise, vec![])
        .await?;
    let observed = within(
        SETTLE_TIMEOUT,
        "the await to end after the promise completed",
        observing,
    )
    .await??;
    let Some(success::Result::Output(output)) = handle_success(&observed) else {
        anyhow::bail!("expected a completed result: {observed:?}");
    };
    assert_eq!(
        output.result,
        Some(invocation_session_result::Result::MethodResult(
            schema_value(&7u64).try_into().unwrap()
        ))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        7
    );
    assert!(matches!(
        handle_success(
            &handle_operation(&executor, &target, &target.agent_id, key, Operation::Cancel).await?
        ),
        Some(success::Result::Cancelled(false))
    ));
    assert_eq!(
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Await).await?,
        observed
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn invocation_handle_result_outage_is_not_a_recorded_failure_or_missing_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| config.oplog.max_payload_size = 1)),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationServer", "handle-result-outage");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
        .await?;
    let key = complete_with_an_external_result(&executor, &target).await?;
    let result_payload =
        external_result_payload_of(&executor.stored_oplog(&target.agent_id).await, key)
            .expect("the result must be stored outside the oplog");

    let executor = executor.restart(Teardown::Drop).await?;
    executor.set_oplog_download_outage_for_payload(&target.agent_id, result_payload.clone());
    let unavailable =
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Await).await?;
    assert!(
        matches!(&unavailable, response::Result::Failure(_))
            && !matches!(
                handle_error(&unavailable),
                Some(
                    WorkerExecutorError::PermissionDenied { .. }
                        | WorkerExecutorError::AgentNotFound { .. }
                )
            ),
        "an unreadable result is an operational failure, not a denial or a missing invocation: {unavailable:?}"
    );
    assert!(
        executor
            .oplog_download_outage_hits(&target.agent_id)
            .contains(&result_payload)
    );
    assert!(matches!(
        handle_success(
            &handle_operation(
                &executor,
                &target,
                &target.agent_id,
                InvocationId(uuid::Uuid::new_v4()),
                Operation::Await
            )
            .await?
        ),
        Some(success::Result::NotFound(_))
    ));
    // The same record becomes readable again; an outage must not replace its terminal.
    executor.set_oplog_download_outage(&target.agent_id, false);
    let available =
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Await).await?;
    assert!(matches!(
        handle_success(&available),
        Some(success::Result::Output(_))
    ));
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        19
    );
    Ok(())
}

/// Invokes `inc_global_by(19)` on `target` as its own call and waits until the invocation is
/// completed. The executor of the outage test stores every result outside the oplog.
async fn complete_with_an_external_result(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
) -> anyhow::Result<InvocationId> {
    let worker = executor.active_agent(target).await.unwrap().primary();
    let key = InvocationId(uuid::Uuid::new_v4());
    worker
        .clone()
        .invoke(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: key,
            method_name: "inc_global_by".to_string(),
            input: data_value!(19u64).into_parts().1.try_into().unwrap(),
            allow_streams: false,
            invocation_context: InvocationContextStack::fresh(),
            parent_invocation: None,
            caller: callers::agent_in(
                target.agent_id,
                AgentTypeName("ScheduledInvocationServer".to_string()),
                worker.get_initial_worker_metadata().fingerprint,
                target.environment_id,
            ),
            scope_card: None,
            authority: None,
        })
        .await?;
    poll_until(
        SETTLE_TIMEOUT,
        INVOCATION_STATE_POLL_INTERVAL,
        "the invocation to complete",
        || async {
            Ok(
                if worker
                    .get_invocation(&key)
                    .await?
                    .is_some_and(|entry| entry.state == InvocationState::Completed)
                {
                    Ok(())
                } else {
                    Err("the invocation is not completed".to_string())
                },
            )
        },
    )
    .await?;
    Ok(key)
}

/// Get and list name each invocation with its state, kind and operation; pages of two list
/// every invocation once, newest change first; cursors and filters are checked.
#[test]
#[timeout("4m")]
async fn invocations_are_read_by_id_and_listed_in_pages(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "invocation-reads");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "invocation-reads-owner"),
        )
        .await?;
    let env = component.environment_id;
    let invocation = |key: &InvocationId| AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: *key,
        method_name: "inc_global_by".to_string(),
        input: data_value!(1u64).into_parts().1.try_into().unwrap(),
        allow_streams: false,
        invocation_context: InvocationContextStack::fresh(),
        parent_invocation: None,
        caller: callers::agent(
            owner.agent_id,
            AgentTypeName("ScheduledInvocationClient".to_string()),
        ),
        scope_card: None,
        authority: None,
    };
    executor
        .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
        .await?;
    let owned = target.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let due = Timestamp::now() + SCHEDULED_LATER;

    let cancelled = InvocationId(uuid::Uuid::new_v4());
    worker
        .schedule_invocation(invocation(&cancelled), due)
        .await?;
    assert_eq!(
        worker.cancel_invocation(cancelled, None).await?,
        CancelInvocationOutcome::Withdrawn
    );
    let scheduled = InvocationId(uuid::Uuid::new_v4());
    worker
        .schedule_invocation(invocation(&scheduled), due)
        .await?;
    drop(worker);

    // Get names the state, kind and operation; an unknown ID is no invocation, not an error.
    let got = executor
        .get_invocation(&target.agent_id, env, scheduled)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the scheduled invocation");
    assert_eq!(state_of(&got), InvocationLifecycleState::Scheduled);
    assert_eq!(got.kind, InvocationKind::Method as i32);
    assert_eq!(got.operation.as_deref(), Some("inc_global_by"));
    let cancelled_got = executor
        .get_invocation(&target.agent_id, env, cancelled)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the cancelled invocation");
    assert_eq!(
        state_of(&cancelled_got),
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        executor
            .get_invocation(&target.agent_id, env, InvocationId(uuid::Uuid::new_v4()))
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?,
        None
    );

    // The whole list: the constructor run, the awaited call, the cancelled and the scheduled one.
    let all = executor
        .list_invocations(
            &target.agent_id,
            env,
            ListInvocationsRequest {
                page_size: 100,
                ..Default::default()
            },
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(all.next_cursor, None);
    let ids: Vec<InvocationId> = all.invocations.iter().map(id_of).collect();
    assert_eq!(ids.len(), 4, "{:?}", all.invocations);
    assert_eq!(ids[0], scheduled);
    assert_eq!(ids[1], cancelled);
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
    let constructor_id = InvocationId(uuid::Uuid::new_v5(&fingerprint.0, b"constructor"));
    assert!(all.invocations.iter().any(|summary| summary.kind
        == InvocationKind::Constructor as i32
        && id_of(summary) == constructor_id
        && state_of(summary) == InvocationLifecycleState::Completed
        && summary.operation.is_none()));
    let constructor = executor
        .get_invocation(&target.agent_id, env, constructor_id)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the constructor is readable by its fingerprint-derived ID");
    assert_eq!(constructor.kind, InvocationKind::Constructor as i32);
    assert_eq!(state_of(&constructor), InvocationLifecycleState::Completed);

    // Pages of two give the same invocations in the same order, each once.
    let mut paged = Vec::new();
    let mut cursor: Option<Cursor> = None;
    loop {
        let page = executor
            .list_invocations(
                &target.agent_id,
                env,
                ListInvocationsRequest {
                    page_size: 2,
                    cursor: cursor.clone(),
                    ..Default::default()
                },
            )
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(page.invocations.len() <= 2);
        paged.extend(page.invocations.iter().map(id_of));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(paged, ids);

    // Filters by state and kind.
    let methods_in_flight = executor
        .list_invocations(
            &target.agent_id,
            env,
            ListInvocationsRequest {
                page_size: 100,
                states: vec![
                    InvocationLifecycleState::Scheduled as i32,
                    InvocationLifecycleState::Cancelled as i32,
                ],
                kind: Some(InvocationKind::Method as i32),
                ..Default::default()
            },
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        methods_in_flight
            .invocations
            .iter()
            .map(id_of)
            .collect::<Vec<_>>(),
        vec![scheduled, cancelled]
    );

    // A cursor of another agent, and a malformed one, are invalid requests.
    let first_page = executor
        .list_invocations(
            &target.agent_id,
            env,
            ListInvocationsRequest {
                page_size: 1,
                ..Default::default()
            },
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let foreign = first_page.next_cursor.expect("more than one invocation");
    for bad in [
        foreign,
        Cursor {
            value: "not-a-cursor".to_string(),
        },
    ] {
        let refused = executor
            .list_invocations(
                &owner.agent_id,
                env,
                ListInvocationsRequest {
                    page_size: 1,
                    cursor: Some(bad.clone()),
                    ..Default::default()
                },
            )
            .await?;
        let error =
            WorkerExecutorError::try_from(refused.expect_err("an invalid cursor is refused"));
        assert!(
            matches!(&error, Ok(WorkerExecutorError::InvalidRequest { details }) if details.contains("cursor")),
            "{bad:?}: {error:?}"
        );
    }

    // A deleted agent has no invocations to read.
    executor.delete_worker(&target).await?;
    let gone = executor
        .get_invocation(&target.agent_id, env, scheduled)
        .await?
        .map_err(WorkerExecutorError::try_from);
    assert!(
        matches!(gone, Err(Ok(WorkerExecutorError::AgentNotFound { .. }))),
        "{gone:?}"
    );
    Ok(())
}

/// Lookup finds the caller's keyed invocations on every operation, narrows to one operation,
/// and finds nothing for another caller or a caller without a scope.
#[test]
#[timeout("4m")]
async fn invocations_are_looked_up_by_the_callers_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "invocation-lookup");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let env = component.environment_id;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &server,
            &key,
            "inc_global_by",
            data_value!(3u64),
        )
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &server,
            &key,
            "get_global_value",
            data_value!(),
        )
        .await?;

    let operations = |found: &[InvocationSummary]| {
        let mut operations: Vec<String> = found
            .iter()
            .map(|summary| {
                assert_eq!(state_of(summary), InvocationLifecycleState::Completed);
                summary.operation.clone().unwrap()
            })
            .collect();
        operations.sort();
        operations
    };
    let found = executor
        .lookup_invocations(&target.agent_id, env, &key, None)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        operations(&found),
        vec!["get_global_value", "inc_global_by"]
    );
    let narrowed = executor
        .lookup_invocations(&target.agent_id, env, &key, Some("inc_global_by"))
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(operations(&narrowed), vec!["inc_global_by"]);
    // Each found invocation is the one get reads by its ID.
    let by_id = executor
        .get_invocation(&target.agent_id, env, id_of(&narrowed[0]))
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(by_id.as_ref(), Some(&narrowed[0]));
    // A key nobody used finds nothing.
    assert_eq!(
        executor
            .lookup_invocations(&target.agent_id, env, &IdempotencyKey::fresh(), None)
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?,
        Vec::new()
    );

    let AuthCtx::User(user) = executor.auth_ctx() else {
        anyhow::bail!("the test executor authenticates as a user");
    };
    let mut other = user.clone();
    other.account_id = AccountId::new();
    for caller in [AuthCtx::User(other), AuthCtx::System] {
        let found = executor
            .as_caller(caller.clone())
            .lookup_invocations(&target.agent_id, env, &key, None)
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(found, Vec::new(), "{caller:?}");
    }

    // After a delete and re-create the key finds nothing: the new incarnation derives other IDs.
    executor.delete_worker(&target).await?;
    executor.start_agent(&component.id, server.clone()).await?;
    assert_eq!(
        executor
            .lookup_invocations(&target.agent_id, env, &key, None)
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?,
        Vec::new()
    );
    Ok(())
}

/// An ephemeral agent's finished invocation is listed after its instance is gone: the agent is
/// reconstructed from its oplog, and its few results stay in the exact recent results.
#[test]
#[timeout("4m")]
async fn a_finished_ephemeral_invocation_is_listed_after_its_instance_is_gone(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let ephemeral = agent_key!("ScheduledEphemeralTarget", "invocation-reads-ephemeral");
    let key = IdempotencyKey::fresh();
    let result = executor
        .invoke_and_await_agent_with_key(&component, &ephemeral, &key, "inc", data_value!(0u64))
        .await?;
    let agent = result.agent_id().clone();
    let env = component.environment_id;

    let listed = executor
        .list_invocations(
            &agent.agent_id,
            env,
            ListInvocationsRequest {
                page_size: 100,
                ..Default::default()
            },
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(listed.invocations.len(), 2, "{:?}", listed.invocations);
    let constructor = &listed.invocations[1];
    assert_eq!(constructor.kind, InvocationKind::Constructor as i32);
    assert_eq!(state_of(constructor), InvocationLifecycleState::Completed);
    let inc = &listed.invocations[0];
    assert_eq!(state_of(inc), InvocationLifecycleState::Completed);
    assert_eq!(inc.operation.as_deref(), Some("inc"));
    let found = executor
        .lookup_invocations(&agent.agent_id, env, &key, None)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(found, vec![inc.clone()]);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn cancelling_a_failed_invocation_handle_preserves_its_recorded_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| {
                Arc::new(HandleManagementAuth::new(Arc::new(AtomicBool::new(true))))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("CancelTester", "failed-handle");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    // This existing fixture deliberately panics for an unknown RPC mode.
    let failed = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "inc_after_stdout",
            data_value!("failure-counter", "invalid-mode"),
        )
        .await;
    assert!(failed.is_err(), "the fixture must have failed");
    let listed = executor
        .list_invocations(
            &target.agent_id,
            target.environment_id,
            ListInvocationsRequest {
                page_size: 100,
                ..Default::default()
            },
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let invocation = listed
        .invocations
        .iter()
        .find(|entry| entry.operation.as_deref() == Some("inc_after_stdout"))
        .expect("the accepted failed invocation");
    assert_eq!(state_of(invocation), InvocationLifecycleState::Failed);
    let key = id_of(invocation);
    let recorded_failure =
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Await).await?;
    assert!(matches!(
        handle_success(&recorded_failure),
        Some(success::Result::InvocationFailure(_))
    ));
    let cancelled =
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Cancel).await?;
    assert!(
        matches!(
            handle_success(&cancelled),
            Some(success::Result::Cancelled(false))
        ),
        "a recorded failed terminal must be a cancellation no-op, got {cancelled:?}"
    );
    assert_eq!(
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Status).await?,
        response::Result::Success(InvocationHandleSuccess {
            result: Some(success::Result::Status(
                InvocationLifecycleState::Failed as i32
            )),
        })
    );
    assert_eq!(
        handle_operation(&executor, &target, &target.agent_id, key, Operation::Await).await?,
        recorded_failure
    );
    Ok(())
}

/// How long the test waits for the agent to block and for the queued call to be pending.
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the test lists the pending invocations while it waits for the queued call.
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A shown-claims read names the request entry that the reader may read. A pending
/// invocation's request entry changes when it starts: a read that names the pending entry then
/// gets no caller and the started entry, and a read that names the started entry gets the
/// claims. A shown-claims read without a named entry is an invalid request.
#[test]
#[timeout("4m")]
async fn a_shown_claims_read_gets_the_caller_only_of_the_named_request_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("RpcBlockingCounter", "request-entry-pin");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let env = component.environment_id;
    let caller = callers::user_with_claims(
        "https://pin.test",
        "pin-user",
        r#"{"email":"pin-user@example.com"}"#,
    );

    // `await_promise` blocks the agent, so the call of the user stays pending behind it.
    let promise: PromiseId = executor
        .invoke_and_await_typed(&component, &agent, "create_promise", data_value!())
        .await?;
    let blocking = tokio::spawn({
        let (executor, component, agent) = (executor.clone(), component.clone(), agent.clone());
        let params = data_value!(promise.clone());
        async move {
            executor
                .invoke_and_await_agent(&component, &agent, "await_promise", params)
                .await
        }
    });
    executor
        .wait_for_status(&target, AgentStatus::Suspended, WAIT_TIMEOUT)
        .await?;
    let queued = tokio::spawn({
        let (executor, component, agent) = (executor.clone(), component.clone(), agent.clone());
        let caller = caller.clone();
        async move {
            executor
                .invoke_and_await_agent_as_caller(
                    &component,
                    &agent,
                    caller,
                    "get_value",
                    data_value!(),
                )
                .await
        }
    });
    let invocation_id = poll_until(
        WAIT_TIMEOUT,
        PENDING_POLL_INTERVAL,
        "the call of the user to become pending",
        || async {
            let pending = executor
                .list_invocations(
                    &target.agent_id,
                    env,
                    ListInvocationsRequest {
                        page_size: 100,
                        states: vec![InvocationLifecycleState::Pending as i32],
                        ..Default::default()
                    },
                )
                .await?
                .map_err(|error| anyhow!("{error:?}"))?;
            Ok(pending
                .invocations
                .iter()
                .find(|summary| summary.operation.as_deref() == Some("get_value"))
                .map(id_of)
                .ok_or_else(|| format!("pending: {:?}", pending.invocations)))
        },
    )
    .await?;
    let read = |claims: ClaimVisibility, expected_request_index: Option<u64>| {
        executor.get_invocation_with_caller(
            &target.agent_id,
            env,
            invocation_id,
            true,
            claims,
            expected_request_index,
        )
    };

    // The pending invocation: its request entry is its `PendingAgentInvocation` entry.
    let pending = read(ClaimVisibility::Hidden, None)
        .await?
        .map_err(|error| anyhow!("{error:?}"))?;
    let pending_index = pending
        .request_index
        .ok_or_else(|| anyhow!("a pending invocation has a request entry"))?;
    let hidden = PublicCaller::try_from(
        pending
            .caller
            .ok_or_else(|| anyhow!("the pending entry records the caller"))?,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(hidden, PublicCaller::new(&caller, ClaimVisibility::Hidden));

    // The invocation starts: its request entry is now its `AgentInvocationStarted` entry.
    executor.complete_promise(&env, &promise, vec![42]).await?;
    blocking.await??;
    queued.await??;

    // A read that names the pending entry gets no caller and the started entry.
    let stale = read(ClaimVisibility::Shown, Some(pending_index))
        .await?
        .map_err(|error| anyhow!("{error:?}"))?;
    assert_eq!(
        stale.caller, None,
        "a read that names the pending entry gets no caller"
    );
    let started_index = stale
        .request_index
        .ok_or_else(|| anyhow!("a started invocation has a request entry"))?;
    assert!(
        started_index > pending_index,
        "{started_index} after {pending_index}"
    );

    // A read that names the started entry gets the claims.
    let shown = read(ClaimVisibility::Shown, Some(started_index))
        .await?
        .map_err(|error| anyhow!("{error:?}"))?;
    assert_eq!(shown.request_index, Some(started_index));
    let shown = PublicCaller::try_from(
        shown
            .caller
            .ok_or_else(|| anyhow!("a read that names the started entry gets the caller"))?,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(shown, PublicCaller::new(&caller, ClaimVisibility::Shown));
    assert!(shown.original.claims().is_some());

    // A shown-claims read without a named entry is an invalid request.
    let refused = read(ClaimVisibility::Shown, None)
        .await?
        .expect_err("a shown-claims read must name a request entry");
    assert!(
        matches!(
            refused.error,
            Some(worker_execution_error::Error::InvalidRequest(_))
        ),
        "{refused:?}"
    );
    Ok(())
}
