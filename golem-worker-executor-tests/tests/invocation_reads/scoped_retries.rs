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

//! Retries of a keyed request of a signed-in caller through a new invocation session, which the
//! A2A operations answer with the task of the first request: a retry reaches the first invocation,
//! whose ID the caller derives from its key, and starts nothing.

use super::*;
use golem_api_grpc::proto::golem::worker::{
    InvocationRejectionReason, InvocationStart, invocation_response,
};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{IdempotencyScope, OwnedInvocationId, PromiseId};
use golem_test_framework::dsl::invocation_session::InvocationStartBuilder;
use golem_worker_executor_test_utils::StoredOplogView;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

/// The key that every request of these tests carries.
const MESSAGE_KEY: &str = "message-1";

/// A request of `mark(value)` on `agent` from `caller`, keyed by `MESSAGE_KEY` under the caller's
/// scope, as the attempt `attempt`.
fn mark_request(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &OwnedAgentId,
    value: u64,
    caller: &Caller,
    attempt: uuid::Uuid,
) -> anyhow::Result<InvocationStart> {
    keyed_request(
        executor
            .invocation(component, "mark")
            .on_agent(agent)
            .input(data_value!(value))?,
        caller,
        attempt,
    )
}

/// `request`, keyed by `MESSAGE_KEY` under the scope of `caller`, as the attempt `attempt`.
fn keyed_request(
    request: InvocationStartBuilder<'_>,
    caller: &Caller,
    attempt: uuid::Uuid,
) -> anyhow::Result<InvocationStart> {
    let mut start = request
        .idempotency_key(&IdempotencyKey::new(MESSAGE_KEY.to_string()))
        .idempotency_scope(IdempotencyScope::of(caller))
        .with_request_key()
        .caller(caller.clone())
        .allow_streams()
        .build()?;
    start.attempt_id = Some(attempt.into());
    Ok(start)
}

/// The session frames that end a session, and the others, in order. A session that sends
/// nothing more within `CALL_TIMEOUT` fails the test.
#[derive(Debug, PartialEq)]
enum Frame {
    Accepted(InvocationId),
    Revoked,
    Finished,
    Rejected(InvocationRejectionReason),
    /// Any other frame, such as the result.
    Other,
    End,
}

async fn session_frames(
    executor: &TestWorkerExecutor,
    start: InvocationStart,
) -> anyhow::Result<Vec<Frame>> {
    let mut session = executor.open_session(start).await?;
    let mut frames = Vec::new();
    loop {
        let frame = match within(CALL_TIMEOUT, "the next session frame", session.next()).await?? {
            Some(invocation_response::Response::Accepted(accepted)) => Frame::Accepted(
                accepted
                    .idempotency_key
                    .expect("an accepted invocation has an ID")
                    .into(),
            ),
            Some(invocation_response::Response::AttachmentRevoked(_)) => Frame::Revoked,
            Some(invocation_response::Response::Finished(_)) => Frame::Finished,
            Some(invocation_response::Response::Rejected(rejected)) => {
                Frame::Rejected(rejected.reason())
            }
            Some(_) => Frame::Other,
            None => Frame::End,
        };
        let end = frame == Frame::End;
        frames.push(frame);
        if end {
            return Ok(frames);
        }
    }
}

/// The agent of a test, after a first `mark(7)` request of `ana` as `attempt` finished.
struct MarkedAgent {
    component: ComponentDto,
    agent: OwnedAgentId,
    ana: Caller,
    attempt: uuid::Uuid,
    invocation: InvocationId,
}

async fn first_request_finished(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    fixture: &PrecompiledComponent,
    name: &str,
) -> anyhow::Result<MarkedAgent> {
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = executor
        .start_agent(&component.id, agent_key!("DurableStreamAgent", name))
        .await?;
    let ana = callers::user("https://idp.example", "ana");
    let attempt = uuid::Uuid::new_v4();
    let frames = session_frames(
        executor,
        mark_request(executor, &component, &agent, 7, &ana, attempt)?,
    )
    .await?;
    let Some(Frame::Accepted(invocation)) = frames.first() else {
        anyhow::bail!("the first request was not accepted: {frames:?}");
    };
    assert!(
        frames.contains(&Frame::Finished),
        "the first request finished: {frames:?}"
    );
    Ok(MarkedAgent {
        invocation: *invocation,
        component,
        agent,
        ana,
        attempt,
    })
}

/// The `AgentInvocationStarted` entries of the agent's oplog for `invocation`.
async fn starts_of(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    invocation: InvocationId,
) -> usize {
    executor
        .stored_oplog(&agent.agent_id)
        .await
        .invocation(&invocation)
        .started
        .len()
}

#[test]
#[timeout("120s")]
async fn a_retry_of_a_finished_request_reaches_its_first_invocation_by_its_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let marked = first_request_finished(&executor, &context, fixture, "retry").await?;

    let mut retries = Vec::new();
    for attempt in [uuid::Uuid::new_v4(), marked.attempt] {
        retries.push(
            session_frames(
                &executor,
                mark_request(
                    &executor,
                    &marked.component,
                    &marked.agent,
                    7,
                    &marked.ana,
                    attempt,
                )?,
            )
            .await?,
        );
    }
    let keyed = OwnedInvocationId::external(
        marked.agent.agent_id,
        executor
            .get_worker_metadata(&marked.agent)
            .await?
            .fingerprint,
        "mark",
        IdempotencyScope::of(&marked.ana),
        Some(&IdempotencyKey::new(MESSAGE_KEY.to_string())),
    )
    .id();

    assert_eq!(
        retries,
        vec![
            vec![
                Frame::Rejected(InvocationRejectionReason::AttemptConflict),
                Frame::End
            ],
            vec![
                Frame::Accepted(marked.invocation),
                Frame::Revoked,
                Frame::End
            ],
        ],
        "a new attempt is refused because the first attempt admitted the key; the first attempt \
         is accepted on the first invocation, and its session ends without Finished because \
         the first attempt's attachment detached"
    );
    assert_eq!(
        keyed, marked.invocation,
        "the caller's scope and key name the first invocation"
    );
    assert_eq!(
        starts_of(&executor, &marked.agent, marked.invocation).await,
        1,
        "no retry ran"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn another_request_under_the_key_of_a_finished_request_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let marked = first_request_finished(&executor, &context, fixture, "another-request").await?;
    let resigned = callers::user_with_claims("https://idp.example", "ana", r#"{"x":1}"#);

    let mut refusals = Vec::new();
    for (what, value, caller, attempt, expected) in [
        (
            "another input as the same attempt",
            8,
            &marked.ana,
            marked.attempt,
            InvocationRejectionReason::IdempotencyConflict,
        ),
        (
            "another input as another attempt",
            8,
            &marked.ana,
            uuid::Uuid::new_v4(),
            InvocationRejectionReason::AttemptConflict,
        ),
        (
            "the same input from another sign-in of the caller, as a new attempt",
            7,
            &resigned,
            uuid::Uuid::new_v4(),
            InvocationRejectionReason::AttemptConflict,
        ),
    ] {
        let frames = session_frames(
            &executor,
            mark_request(
                &executor,
                &marked.component,
                &marked.agent,
                value,
                caller,
                attempt,
            )?,
        )
        .await?;
        refusals.push((what, frames, vec![Frame::Rejected(expected), Frame::End]));
    }

    for (what, frames, expected) in refusals {
        assert_eq!(frames, expected, "{what}");
    }
    assert_eq!(
        starts_of(&executor, &marked.agent, marked.invocation).await,
        1,
        "no refused request ran"
    );
    assert_eq!(
        executor
            .stored_oplog(&marked.agent.agent_id)
            .await
            .invocation_counts()
            .started,
        2,
        "the constructor and the first request are the only invocations of the agent"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_new_attempt_while_the_first_attempt_runs_attached_is_refused_and_runs_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let key = agent_key!("DurableStreamAgent", "running-retry");
    let agent = executor.start_agent(&component.id, key.clone()).await?;
    let gate = PromiseId {
        agent_id: agent.agent_id,
        fingerprint: executor.get_worker_metadata(&agent).await?.fingerprint,
        oplog_idx: OplogIndex::from_u64(
            executor
                .invoke_and_await_agent(&component, &key, "create_output_gate", data_value!())
                .await?
                .into_typed::<u64>()?,
        ),
    };
    let ana = callers::user("https://idp.example", "ana");
    let gated = |attempt| {
        keyed_request(
            executor
                .invocation(&component, "gated_output")
                .on_agent(&agent)
                .input(data_value!())?,
            &ana,
            attempt,
        )
    };
    let mut first = executor.open_session(gated(uuid::Uuid::new_v4())?).await?;
    let invocation: InvocationId = within(CALL_TIMEOUT, "the first acceptance", first.accepted())
        .await??
        .idempotency_key
        .expect("an accepted invocation has an ID")
        .into();

    let retry = session_frames(&executor, gated(uuid::Uuid::new_v4())?).await?;
    executor
        .complete_promise(&component.environment_id, &gate, vec![])
        .await?;
    let first = within(
        CALL_TIMEOUT,
        "the first session",
        first.collect_with_output(),
    )
    .await??;

    assert_eq!(
        retry,
        vec![
            Frame::Rejected(InvocationRejectionReason::AttemptConflict),
            Frame::End
        ],
        "the first attempt admitted the key and still holds its invocation"
    );
    assert!(
        first.terminal.is_success(),
        "the refused retry left the first session alone: {:?}",
        first.terminal
    );
    assert_eq!(
        starts_of(&executor, &agent, invocation).await,
        1,
        "the retry ran nothing"
    );
    Ok(())
}
