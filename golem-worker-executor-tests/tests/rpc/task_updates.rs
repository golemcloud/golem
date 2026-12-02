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
use golem_common::schema::multimodal::{StandardPart, TaskUpdate};
use golem_worker_executor_test_utils::{id_target, start_target_id};
use pretty_assertions::assert_eq;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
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

const PROGRESS_UPDATES: u32 = 6;
const UPDATES_BEFORE_RESTART: usize = 2;
const UPDATE_DELAY_MS: u64 = 300;

/// The updates `A2aHandlerAgent.updates(PROGRESS_UPDATES, _)` streams.
fn expected_updates() -> Vec<TaskUpdate> {
    let mut updates = (0..PROGRESS_UPDATES)
        .map(|i| TaskUpdate::progress([StandardPart::text(format!("step-{i}"))]))
        .collect::<Vec<_>>();
    updates.push(TaskUpdate::Artifact {
        id: "result".to_string(),
        parts: vec![
            StandardPart::text("done"),
            StandardPart::binary(vec![1, 2, 3], "image/png"),
        ],
        append: true,
        last: true,
    });
    updates
}

struct ObservedUpdates {
    updates: Vec<TaskUpdate>,
    offsets: BTreeSet<Vec<u8>>,
    cursor: Option<StreamCursor>,
    ended: bool,
    finished: bool,
}

impl ObservedUpdates {
    fn observe(&mut self, response: InvocationResponse) -> anyhow::Result<()> {
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert!(
                    self.offsets.insert(item.durable_offset.clone()),
                    "an update must be delivered once"
                );
                let value: SchemaValue = item
                    .value
                    .ok_or_else(|| anyhow::anyhow!("the output item omitted its value"))?
                    .try_into()
                    .map_err(anyhow::Error::msg)?;
                self.updates
                    .push(TaskUpdate::from_schema_value(&value).map_err(anyhow::Error::msg)?);
                self.cursor = Some(StreamCursor {
                    stream_id: item.durable_stream_id,
                    last_observed_offset: Some(item.durable_offset),
                });
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Finished(_))
                ));
                self.ended = true;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                self.finished = matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                );
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("the invocation was rejected: {}", rejected.error)
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
#[timeout("3 minutes")]
async fn task_updates_reach_the_caller_intact_across_an_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    task_updates_across_a_restart(last_unique_id, deps, fixture, "A2aHandlerAgent").await
}

#[test]
#[timeout("3 minutes")]
async fn moonbit_task_updates_reach_the_caller_intact_across_an_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_moonbit")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    task_updates_across_a_restart(last_unique_id, deps, fixture, "MoonBitA2aHandler").await
}

#[test]
#[timeout("3 minutes")]
async fn scala_task_updates_reach_the_caller_intact_across_an_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("tool_streaming_scala")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    task_updates_across_a_restart(last_unique_id, deps, fixture, "ScalaA2aHandler").await
}

/// Reads the first updates of `agent_type.updates`, restarts the executor
/// while the producer still runs, and takes the invocation over from the last
/// observed update. Every update must arrive once, in order.
async fn task_updates_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!(agent_type, "task-updates");
    let worker = executor.start_agent(&component.id, agent).await?;
    let metadata = executor.get_worker_metadata(&worker).await?;
    let idempotency_key = IdempotencyKey::fresh();
    let (_, input) = data_value!(PROGRESS_UPDATES, UPDATE_DELAY_MS).into_parts();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            target: Some(id_target(&worker)),
            method_name: Some("updates".to_string()),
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
    let Some(invocation_request::Request::Start(start_frame)) = start_request.request.clone()
    else {
        unreachable!()
    };

    // Read the first updates, then restart the executor while the producer still runs.
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(1);
    requests.send(start_request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let first = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("the session ended before acceptance"))?;
    state
        .validate_response(&first)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = first.response else {
        anyhow::bail!("expected acceptance, got {first:?}");
    };
    let accepted = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
    let mut observed = ObservedUpdates {
        updates: vec![],
        offsets: BTreeSet::new(),
        cursor: None,
        ended: false,
        finished: false,
    };
    while observed.updates.len() < UPDATES_BEFORE_RESTART {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("the session ended before the restart"))?;
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        observed.observe(response)?;
    }
    assert!(
        !observed.ended,
        "the producer must still run at the restart"
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(requests);
    drop(responses);
    drop(executor);

    // Take the invocation over on a new executor from the last observed update.
    let executor = start(deps, &context).await?;
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: accepted.idempotency_key,
            agent_id: start_target_id(&start_frame),
            environment_id: start_frame.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start_frame.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Takeover as i32,
            cursors: observed.cursor.clone().into_iter().collect(),
            auth_ctx: start_frame.auth_ctx.clone(),
            caller: start_frame.caller.clone(),
        })),
    };
    let mut state = InvocationSessionState::default();
    state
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
    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        observed.observe(response)?;
    }
    drop(requests);

    assert!(state.is_complete());
    assert!(observed.ended, "the update stream must end once");
    assert!(observed.finished, "the invocation must succeed");
    assert_eq!(
        observed.updates,
        expected_updates(),
        "every update must arrive once, in order, with its case and fields"
    );
    Ok(())
}
