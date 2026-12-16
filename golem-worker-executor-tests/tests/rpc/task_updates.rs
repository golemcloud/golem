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
use golem_api_grpc::proto::golem::worker::{AgentInvocationMode, InvocationFreshnessDisposition};
use golem_common::schema::multimodal::{StandardPart, TaskUpdate};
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

/// What the caller observed of the update stream, over both sessions.
#[derive(Default)]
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!(agent_type, "task-updates");
    let worker = executor.start_agent(&component.id, agent).await?;
    let metadata = executor.get_worker_metadata(&worker).await?;
    let start = executor
        .invocation(&component, "updates")
        .on_agent(&worker)
        .input(data_value!(PROGRESS_UPDATES, UPDATE_DELAY_MS))?
        .with_request_key()
        .allow_streams()
        .mode(AgentInvocationMode::Await)
        .freshness(InvocationFreshnessDisposition::MayExist)
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .build()?;

    // Read the first updates, then restart the executor while the producer still runs.
    let mut session = executor.open_session(start.clone()).await?;
    let accepted = session.accepted().await?;
    let mut observed = ObservedUpdates::default();
    while observed.updates.len() < UPDATES_BEFORE_RESTART {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("the session ended before the restart"))?;
        observed.observe(response)?;
    }
    assert!(
        !observed.ended,
        "the producer must still run at the restart"
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(session);
    let executor = executor.restart(Teardown::Drop).await?;

    // Take the invocation over on the new executor from the last observed update.
    let mut resume = resume_attach(&start, &accepted);
    resume.operation = ResumeOperation::Takeover as i32;
    resume.cursors = observed.cursor.clone().into_iter().collect();
    let mut session = executor.resume_session(resume).await?;
    while let Some(response) = session.message().await? {
        observed.observe(response)?;
    }

    // Every update arrives once, in order, and the invocation succeeds.
    assert!(session.is_complete());
    assert!(observed.ended, "the update stream must end once");
    assert!(observed.finished, "the invocation must succeed");
    assert_eq!(
        observed.updates,
        expected_updates(),
        "every update must arrive once, in order, with its case and fields"
    );
    Ok(())
}
