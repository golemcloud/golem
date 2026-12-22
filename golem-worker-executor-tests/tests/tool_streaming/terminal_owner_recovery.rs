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
use golem_common::model::durable_stream::StreamTerminalOrigin;
use golem_common::model::oplog::{
    DurableStreamEventSummary, DurableStreamOutcome, DurableStreamTerminalOutcome, OplogErrorKind,
};
use test_r::test;

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn failed_standalone_owner_cold_recovery_finishes_session_without_guest_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let mut call = executor
        .standalone_tool(
            &fixture.tools.component,
            fixture.tools.deployment.registered_tools[&tool].type_id,
            "streaming",
            "terminal-owner",
            &IdempotencyKey::new("cold-failed-session".into()),
            ToolValueInput {
                value: "native-order".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    call.request.external_tool.as_mut().unwrap().stdout = true;
    crash_before_session_finished(fixture, executor, call, AgentStatus::Failed).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn exited_standalone_owner_cold_recovery_finishes_session_without_guest_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let mut call = executor
        .standalone_tool(
            &fixture.tools.component,
            fixture.tools.deployment.registered_tools[&tool].type_id,
            "streaming",
            "terminal-owner",
            &IdempotencyKey::new("cold-exited-session".into()),
            ToolValueInput {
                value: "owner-exit".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    call.request.external_tool.as_mut().unwrap().stdout = true;
    crash_before_session_finished(fixture, executor, call, AgentStatus::Exited).await
}

fn session_finished(entry: &OplogEntry) -> bool {
    matches!(
        entry,
        OplogEntry::StreamSession {
            summary: Some(DurableStreamEventSummary::SessionFinished { .. }),
            ..
        }
    )
}

async fn crash_before_session_finished(
    fixture: StandaloneFixture,
    executor: TestWorkerExecutor,
    call: StandaloneToolCall,
    status: AgentStatus,
) -> anyhow::Result<()> {
    let mut overrides = fixture.overrides.clone();
    let configure = overrides.configure.clone();
    overrides.configure = Some(Arc::new(move |config| {
        if let Some(configure) = &configure {
            configure(config);
        }
        config.oplog.max_operations_before_commit = u64::MAX;
    }));
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let mut gate = executor
        .gate_before_next_oplog_commit(&call.owned.agent_id, session_finished)
        .await;
    if status == AgentStatus::Failed {
        fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    }
    let session = call.attach(&executor).await?;
    if status == AgentStatus::Failed {
        within(
            SETTLE_TIMEOUT,
            "the failed-prefix invocation's held effect",
            fixture.effect_gate.arrived.notified(),
        )
        .await?;
        let history = executor.stored_oplog(&call.owned.agent_id).await;
        let start = history
            .iter()
            .position(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
            .expect("the session invocation started");
        // This persisted-prefix fixture tests maintenance of a fatal root error. It does not
        // claim that an isolated tool-body trap fails the primary owner.
        executor
            .add_and_commit_oplog_entry(
                &call.owned.agent_id,
                OplogEntry::error(
                    None,
                    OplogErrorKind::Invocation,
                    Some(call.invocation_id),
                    golem_common::model::oplog::AgentError::DeterministicTrap(
                        "fatal owner prefix".into(),
                    ),
                    OplogIndex::from_u64(start as u64 + 1),
                    None,
                    None,
                    None,
                ),
            )
            .await?;
    }
    within(
        SETTLE_TIMEOUT,
        "the terminal owner's first session Finished commit",
        gate.entered(),
    )
    .await?;
    let before = executor.stored_oplog(&call.owned.agent_id).await;
    let mut prepared = false;
    for entry in &before {
        if let OplogEntry::StreamSession { record, .. } = entry
            && matches!(
                executor
                    .stored_payload(&call.owned.agent_id, record.clone())
                    .await?,
                StreamSessionRecord::Prepared(_)
            )
        {
            prepared = true;
        }
    }
    assert!(
        prepared,
        "the session Prepared payload must be durable before the crash"
    );
    assert!(!before.iter().any(session_finished));
    assert!(!before.contains(&gate.entry()));
    let expected_starts = 1;
    assert_eq!(
        before
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
            .count(),
        expected_starts
    );
    match status {
        AgentStatus::Failed => assert!(
            before.iter().any(|entry| matches!(
                entry,
                OplogEntry::Error { kind, .. } if *kind != OplogErrorKind::Recovery
            )),
            "the fatal root Error must be durable before the crash"
        ),
        AgentStatus::Exited => assert_eq!(
            before
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::Exited { .. }))
                .count(),
            1,
            "the real WASI exit must be durable before the crash"
        ),
        _ => unreachable!(),
    }
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.effect_gate.attempts.load(Ordering::SeqCst),
        expected_starts
    );
    let owner_loads = fixture.owner_loads();
    gate.abort();
    let executor = executor.restart(Teardown::Drop).await?;
    drop(gate);
    drop(session);
    verify_cold_terminal_session(&fixture, &executor, &call, status, &before, owner_loads).await
}

async fn verify_cold_terminal_session(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    status: AgentStatus,
    before: &[OplogEntry],
    owner_loads: usize,
) -> anyhow::Result<()> {
    // Storage reads cannot acquire the target and accidentally drive its reconciler.
    spin_until(SETTLE_TIMEOUT, "cold terminal session cleanup", || async {
        let history = executor.stored_oplog(&call.owned.agent_id).await;
        Ok(if history.iter().any(session_finished) {
            Ok(())
        } else {
            Err("shard recovery has not committed session Finished".into())
        })
    })
    .await?;
    let after = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(
        after.iter().filter(|entry| session_finished(entry)).count(),
        1
    );
    assert_eq!(&after[..before.len()], before);
    assert!(
        matches!(
            &after[before.len()..],
            [
                OplogEntry::StreamTerminal {
                    summary: Some(DurableStreamEventSummary::Terminal {
                        outcome: DurableStreamTerminalOutcome::Failed,
                        origin: StreamTerminalOrigin::Control,
                    }),
                    ..
                },
                OplogEntry::StreamSession {
                    summary: Some(DurableStreamEventSummary::SessionFinished {
                        outcome: DurableStreamOutcome::Error,
                    }),
                    ..
                }
            ]
        ),
        "cold cleanup must only fail stdout and finish the session: {:?}",
        &after[before.len()..]
    );
    assert_eq!(
        fixture.owner_loads(),
        owner_loads,
        "cleanup must not load the primary guest"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.effect_gate.attempts.load(Ordering::SeqCst), 1);
    // Inspect public health only after storage has proved rediscovery without an API lookup.
    assert_eq!(
        executor.get_worker_metadata(&call.owned).await?.status,
        status
    );
    assert_eq!(executor.stored_oplog(&call.owned.agent_id).await, after);
    assert_eq!(fixture.owner_loads(), owner_loads);
    Ok(())
}
