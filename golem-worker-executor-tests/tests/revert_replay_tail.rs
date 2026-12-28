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
use crate::unreadable_call_paths::{StoredOplogRows, decoded_after};
use golem_common::model::agent::{
    ParsedAgentKey, RevertLastInvocations, RevertToOplogIndex, RevertWorkerTarget,
};
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::payload::{
    HostRequestGolemApiRevertAgent, HostResponseGolemApiUnit,
};
use golem_common::model::oplog::{
    OplogEntry, PublicAgentInvocationResult, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentStatus, OplogIndex, OwnedAgentId};
use golem_common::schema::FromSchema;
use golem_common::serialization::{decode, serialize};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::dsl::{GATE_TIMEOUT, within};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor_test_utils::Teardown;
use golem_worker_executor_test_utils::{
    EmulatedRegistryService, EmulatedWorkerService, LastUniqueId, PrecompiledComponent,
    ReplayAdmissionStage, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, WorkerServiceOptions, initial_card, start_with_overrides,
};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("120s")]
async fn revert_last_invocations_hides_target_existence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = EmulatedRegistryService::start().await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_registry(&registry),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    registry.add_card(initial_card(&component, "GolemHostApi")?);

    // The callers revert the last 4 invocations of each target.
    let missing = executor
        .start_agent(&component.id, agent_key!("GolemHostApi", "missing"))
        .await?;
    executor.delete_worker(&missing).await?;
    let short_history =
        RevertTarget::start(&executor, &component, "insufficient-history", 0).await?;
    let long_history = RevertTarget::start(&executor, &component, "enough-history", 6).await?;

    // None of these grants lets the caller revert the target with enough history at its
    // resolved cut. The grant for every verb with an empty resource also covers `revert`, but
    // only at the empty resource.
    let callers = [
        ("no-revert-grant", Vec::new()),
        (
            "view-only",
            vec!["agent(?env/*/*) @ * : view : *".to_string()],
        ),
        (
            "empty-resource-grant",
            vec!["agent(?env/*/*) @ * : * : ".to_string()],
        ),
        (
            "own-component-revert",
            vec!["agent(?env/own-component-revert/*) @ * : revert : *".to_string()],
        ),
    ];
    for (name, grants) in callers {
        let caller_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant(
                "GolemHostApi",
                grants
                    .iter()
                    .map(|grant| parse_polymorphic_permission(grant))
                    .collect::<Result<Vec<_>, _>>()?,
            )
            .store()
            .await?;
        registry.add_card(initial_card(&caller_component, "GolemHostApi")?);
        let caller = agent_key!("GolemHostApi", name);
        let caller_id = executor
            .start_agent(&caller_component.id, caller.clone())
            .await?;

        for (state, target_id) in [
            ("missing", &missing),
            (short_history.name, &short_history.agent_id),
            (long_history.name, &long_history.agent_id),
        ] {
            let result = executor
                .invoke_and_await_agent(
                    &caller_component,
                    &caller,
                    "revert_last_invocations_result",
                    data_value!(target_id.agent_id, 4u64),
                )
                .await?
                .into_typed::<Result<(), String>>()?;

            assert_eq!(
                result,
                Err("AgentOperationError::PermissionDenied".to_string()),
                "{name} asking about {state}"
            );
            let caller_oplog = settled_oplog(&executor, &caller_id).await?;
            let start = caller_oplog
                .starts_of("golem::api::revert_worker")
                .last()
                .copied()
                .expect("the refused call is recorded");
            let PublicOplogEntry::Start(parameters) = &start.entry else {
                unreachable!();
            };
            assert_eq!(
                HostRequestGolemApiRevertAgent::from_value(
                    parameters
                        .request
                        .as_ref()
                        .expect("recorded request")
                        .value(),
                )?,
                HostRequestGolemApiRevertAgent {
                    agent_id: target_id.agent_id,
                    target: RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                        number_of_invocations: 4,
                    }),
                    resolved_revert: None,
                },
                "the request of {name} must not describe the history of {state}"
            );
            assert_eq!(
                parameters.denial.as_deref(),
                Some("agent operation permission denied"),
                "{name} asking about {state}"
            );
            assert_eq!(
                caller_oplog
                    .call(start.oplog_index)
                    .end_response::<HostResponseGolemApiUnit>()?
                    .result,
                Err("agent operation permission denied".to_string()),
                "{name} asking about {state}"
            );
            OplogShape::of(&caller_oplog).assert_settled();
        }

        assert!(
            executor.get_worker_metadata_opt(&missing).await?.is_none(),
            "a denial to {name} must not create the missing target"
        );
        for target in [&short_history, &long_history] {
            let target_after = settled_oplog(&executor, &target.agent_id).await?;
            assert_eq!(
                target_after, target.oplog_before,
                "a denial to {name} must not change {}",
                target.name
            );
            OplogShape::of(&target_after).assert_settled();
        }
    }

    // The default card may revert every agent of the environment at every cutoff. A failed
    // resolution still refuses it: the error describes the target's history, and the owner of a
    // missing ID would come from the current implementer of its type, not from the component
    // that created an existing agent with the same type tag.
    let default_caller = agent_key!("GolemHostApi", "default-card");
    executor
        .start_agent(&component.id, default_caller.clone())
        .await?;
    for (state, target_id) in [
        ("missing", &missing),
        (short_history.name, &short_history.agent_id),
    ] {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &default_caller,
                "revert_last_invocations_result",
                data_value!(target_id.agent_id, 4u64),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(
            result,
            Err("AgentOperationError::PermissionDenied".to_string()),
            "a failed resolution of {state} must refuse also a caller that may revert every agent"
        );
    }
    assert_eq!(
        settled_oplog(&executor, &short_history.agent_id).await?,
        short_history.oplog_before,
        "a failed resolution must not change the target"
    );
    Ok(())
}

/// A target of a refused revert, with its oplog before any caller asked about it.
struct RevertTarget {
    name: &'static str,
    agent_id: OwnedAgentId,
    oplog_before: Vec<PublicOplogEntryWithIndex>,
}

impl RevertTarget {
    /// Starts the agent `name` and invokes it `invocations` times.
    async fn start(
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        name: &'static str,
        invocations: usize,
    ) -> anyhow::Result<Self> {
        let agent = agent_key!("GolemHostApi", name);
        let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
        for _ in 0..invocations {
            executor
                .invoke_and_await_agent(
                    component,
                    &agent,
                    "get_self_metadata_result",
                    data_value!(),
                )
                .await?;
        }
        let oplog_before = settled_oplog(executor, &agent_id).await?;
        Ok(Self {
            name,
            agent_id,
            oplog_before,
        })
    }
}

#[test]
#[timeout("120s")]
async fn replay_tail_revert_authorizes_the_resolved_index(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = EmulatedRegistryService::start().await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_registry(&registry),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    registry.add_card(initial_card(&component, "GolemHostApi")?);
    let target = agent_key!("GolemHostApi", "revert-index-target");
    let target_id = executor.start_agent(&component.id, target.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    let target_before = settled_oplog(&executor, &target_id).await?;
    let retained = target_before
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("target invocation")
        .oplog_index
        .previous();

    let forbidden =
        parse_polymorphic_permission(&format!("agent(?env/*/*) @ * : revert : {retained}"))?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("revert-index-caller")
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .negative
                .push(forbidden);
        })
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "revert-index-caller");
    registry.add_card(initial_card(&component, "GolemHostApi")?);
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
    let denied = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "revert_last_invocations_result",
            data_value!(target_id.agent_id, 1u64),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(
        denied,
        Err("AgentOperationError::PermissionDenied".to_string())
    );
    let before = executor.get_oplog(&caller_id, OplogIndex::INITIAL).await?;
    let invocation = before
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("revert invocation")
        .oplog_index;

    // Retain the guest invocation but remove its first host call, so reconstruction reaches
    // revert-agent while replay is active and must publish live before resolving the target.
    executor
        .revert(
            &caller_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: invocation,
            }),
        )
        .await?;
    // The revert itself continues the retained invocation; the oplog reads do not start it.
    let reverted_at = before.last().unwrap().oplog_index;
    executor
        .wait_for_oplog(
            &caller_id,
            SETTLE_TIMEOUT,
            "the retained invocation to finish after the revert",
            |oplog| {
                oplog.iter().any(|entry| {
                    entry.oplog_index > reverted_at
                        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
            },
        )
        .await?;
    let after = settled_oplog(&executor, &caller_id).await?;
    let start = after
        .iter()
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if entry.oplog_index > before.last().unwrap().oplog_index
                    && start.function_name == "golem::api::revert_worker" =>
            {
                Some(start)
            }
            _ => None,
        })
        .expect("replay-tail revert Start");
    let request = HostRequestGolemApiRevertAgent::from_value(
        start.request.as_ref().expect("recorded request").value(),
    )?;
    assert_eq!(
        request.resolved_revert, None,
        "a denied request must not record the resolved cut"
    );
    assert_eq!(
        start.denial.as_deref(),
        Some("agent operation permission denied")
    );
    let target_after = executor.get_oplog(&target_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        target_before.last().unwrap().oplog_index,
        target_after.last().unwrap().oplog_index
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn count_revert_denies_a_grant_for_the_next_index(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = IndexGrantFixture::start(last_unique_id, deps, host_api_tests).await?;
    // A grant for the next index does not cover the resolved cut.
    let adjacent = IndexGrantCaller::start(
        &fixture,
        host_api_tests,
        "adjacent-index",
        fixture.retained.next(),
    )
    .await?;

    let denied = adjacent
        .revert_last_invocation(&fixture.executor, &fixture.target.agent_id)
        .await?;

    assert_eq!(
        denied.result,
        Err("AgentOperationError::PermissionDenied".to_string())
    );
    assert_eq!(denied.revert_starts, 1);
    assert_eq!(
        denied.resolved_cut, None,
        "only an admitted request records the resolved cut"
    );
    assert_eq!(
        denied.denial.as_deref(),
        Some("agent operation permission denied")
    );
    assert_eq!(
        settled_oplog(&fixture.executor, &fixture.target.agent_id).await?,
        fixture.target.oplog_before,
        "a denial must not revert"
    );
    OplogShape::of(&denied.oplog).assert_settled();
    assert_eq!(
        adjacent
            .revert_last_invocation(&fixture.executor, &fixture.missing)
            .await?
            .result,
        Err("AgentOperationError::PermissionDenied".to_string()),
        "a grant for one oplog index must not reveal a resolution error"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn count_revert_admits_a_grant_for_the_resolved_index(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = IndexGrantFixture::start(last_unique_id, deps, host_api_tests).await?;
    // A grant for exactly the resolved index admits the call.
    let exact =
        IndexGrantCaller::start(&fixture, host_api_tests, "exact-index", fixture.retained).await?;

    let admitted = exact
        .revert_last_invocation(&fixture.executor, &fixture.target.agent_id)
        .await?;

    assert_eq!(admitted.revert_starts, 1);
    assert_eq!(
        admitted.resolved_cut,
        Some(fixture.retained),
        "only an admitted request records the resolved cut"
    );
    assert_eq!(
        admitted.denial, None,
        "an exact-index grant must admit the call"
    );
    assert_eq!(admitted.result, Ok(()), "the admitted revert must succeed");
    let target_before = &fixture.target.oplog_before;
    let target_after = settled_oplog(&fixture.executor, &fixture.target.agent_id).await?;
    assert_eq!(
        target_after[..target_before.len()],
        target_before[..],
        "a revert keeps the earlier history"
    );
    let dropped = target_after[target_before.len()..]
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Revert(revert) => Some(revert.dropped_region.start),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        dropped,
        vec![fixture.retained.next()],
        "the target must drop everything after the authorized index"
    );
    OplogShape::of(&admitted.oplog).assert_settled();
    assert_eq!(
        exact
            .revert_last_invocation(&fixture.executor, &fixture.missing)
            .await?
            .result,
        Err("AgentOperationError::PermissionDenied".to_string()),
        "a grant for one oplog index must not reveal a resolution error"
    );
    Ok(())
}

/// An executor whose emulated worker service runs an admitted revert, a target with two
/// invocations, and a missing agent.
struct IndexGrantFixture {
    executor: TestWorkerExecutor,
    target: RevertTarget,
    /// The last entry that a revert of the target's last invocation keeps.
    retained: OplogIndex,
    missing: OwnedAgentId,
    registry: EmulatedRegistryService,
    /// Kept so that the worker service serves the executor for the fixture's lifetime.
    _worker_service: EmulatedWorkerService,
    context: TestContext,
}

impl IndexGrantFixture {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let registry = EmulatedRegistryService::start().await?;
        let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::default()
                .with_registry(&registry)
                .with_worker_service(&worker_service),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        registry.add_card(initial_card(&component, "GolemHostApi")?);
        let target = RevertTarget::start(&executor, &component, "revert-index-target", 2).await?;
        // Reverting the last invocation keeps everything before its start.
        let retained = target
            .oplog_before
            .iter()
            .rev()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .expect("target invocation")
            .oplog_index
            .previous();
        let missing = executor
            .start_agent(
                &component.id,
                agent_key!("GolemHostApi", "revert-index-missing"),
            )
            .await?;
        executor.delete_worker(&missing).await?;
        Ok(Self {
            executor,
            target,
            retained,
            missing,
            registry,
            _worker_service: worker_service,
            context,
        })
    }
}

/// A caller whose card grants `revert` on every agent at one oplog index only.
struct IndexGrantCaller {
    component: ComponentDto,
    caller: ParsedAgentKey,
    caller_id: OwnedAgentId,
}

/// A `revert_last_invocations_result` call of an [`IndexGrantCaller`], with the caller's
/// oplog after it.
struct IndexGrantRevert {
    result: Result<(), String>,
    /// The number of revert `Start` entries in the caller's oplog.
    revert_starts: usize,
    /// The resolved cut in the request of the last revert `Start`.
    resolved_cut: Option<OplogIndex>,
    /// The denial of the last revert `Start`.
    denial: Option<String>,
    oplog: Vec<PublicOplogEntryWithIndex>,
}

impl IndexGrantCaller {
    async fn start(
        fixture: &IndexGrantFixture,
        host_api_tests: &PrecompiledComponent,
        name: &'static str,
        index: OplogIndex,
    ) -> anyhow::Result<Self> {
        let IndexGrantFixture {
            executor,
            registry,
            context,
            ..
        } = fixture;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant(
                "GolemHostApi",
                [parse_polymorphic_permission(&format!(
                    "agent(?env/*/*) @ * : revert : {index}"
                ))?],
            )
            .store()
            .await?;
        registry.add_card(initial_card(&component, "GolemHostApi")?);
        let caller = agent_key!("GolemHostApi", name);
        let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
        Ok(Self {
            component,
            caller,
            caller_id,
        })
    }

    /// Reverts the last invocation of `target`.
    async fn revert_last_invocation(
        &self,
        executor: &TestWorkerExecutor,
        target: &OwnedAgentId,
    ) -> anyhow::Result<IndexGrantRevert> {
        let result = executor
            .invoke_and_await_agent(
                &self.component,
                &self.caller,
                "revert_last_invocations_result",
                data_value!(target.agent_id, 1u64),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        let oplog = settled_oplog(executor, &self.caller_id).await?;
        let starts = oplog.starts_of("golem::api::revert_worker");
        let revert_starts = starts.len();
        let PublicOplogEntry::Start(start) = &starts.last().expect("the call is recorded").entry
        else {
            unreachable!();
        };
        let request = HostRequestGolemApiRevertAgent::from_value(
            start.request.as_ref().expect("recorded request").value(),
        )?;
        let denial = start.denial.clone();
        Ok(IndexGrantRevert {
            result,
            revert_starts,
            resolved_cut: request
                .resolved_revert
                .map(|resolved| resolved.last_oplog_index),
            denial,
            oplog,
        })
    }
}

#[test]
#[timeout("120s")]
async fn revert_resolution_errors_survive_replay_tail_and_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for missing in [false, true] {
        let context = TestContext::new(last_unique_id);
        let mut executor = start_with_overrides(deps, &context, Default::default()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target = agent_key!("GolemHostApi", format!("resolution-target-{missing}"));
        let target_id = executor.start_agent(&component.id, target.clone()).await?;
        if missing {
            executor.delete_worker(&target_id).await?;
        }
        let count = if missing { 1u64 } else { 4u64 };
        // The default card may revert every agent at every cutoff. A failed resolution still
        // refuses it.
        let refusal = "agent operation permission denied".to_string();
        let guest_error = "AgentOperationError::PermissionDenied".to_string();
        let caller = agent_key!("GolemHostApi", format!("resolution-caller-{missing}"));
        let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
        let error = executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "revert_last_invocations_result",
                data_value!(target_id.agent_id, count),
            )
            .await?
            .into_typed::<Result<(), String>>()?
            .expect_err("count resolution must fail");
        assert_eq!(error, guest_error);
        let before = settled_oplog(&executor, &caller_id).await?;
        OplogShape::of(&before).assert_settled();
        let live_starts = before.starts_of("golem::api::revert_worker");
        assert_eq!(live_starts.len(), 1);
        let PublicOplogEntry::Start(live_start) = &live_starts[0].entry else {
            unreachable!();
        };
        assert_eq!(live_start.denial.as_ref(), Some(&refusal));
        assert_eq!(
            before
                .call(live_starts[0].oplog_index)
                .end_response::<HostResponseGolemApiUnit>()?
                .result,
            Err(refusal.clone())
        );
        let invocation = before
            .iter()
            .rev()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .unwrap()
            .oplog_index;
        // Remove the failed call, but retain its invocation so it runs at the replay tail.
        executor
            .revert(
                &caller_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: invocation,
                }),
            )
            .await?;
        executor.resume(&caller_id, true).await?;
        executor
            .wait_for_status(&caller_id, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let after = settled_oplog(&executor, &caller_id).await?;
        let start = after
            .iter()
            .find(|entry| {
                entry.oplog_index > before.last().unwrap().oplog_index
                    && matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::api::revert_worker" && start.denial.is_some())
            })
            .expect("failed replay-tail resolution must record its rejection in Start");
        let PublicOplogEntry::Start(replayed_start) = &start.entry else {
            unreachable!();
        };
        assert_eq!(replayed_start.denial.as_ref(), Some(&refusal));
        assert_eq!(
            after
                .call(start.oplog_index)
                .end_response::<HostResponseGolemApiUnit>()?
                .result,
            Err(refusal.clone())
        );
        assert_eq!(
            revert_guest_results(
                after
                    .iter()
                    .filter(|entry| entry.oplog_index > before.last().unwrap().oplog_index)
            )?,
            vec![Err(error.clone())],
            "the replay tail must return the refusal to the guest"
        );

        // Both failures would now resolve successfully. Historical replay must not consult
        // this newer target state, even if the rejection's End is lost.
        if missing {
            executor.start_agent(&component.id, target.clone()).await?;
        }
        for _ in 0..6 {
            executor
                .invoke_and_await_agent(
                    &component,
                    &target,
                    "get_self_metadata_result",
                    data_value!(),
                )
                .await?;
        }
        let target_before = settled_oplog(&executor, &target_id).await?;
        executor
            .revert(
                &caller_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: start.oplog_index,
                }),
            )
            .await?;
        // Checks that the retained refusal returns its recorded result after a restart, and that
        // the target does not change.
        let assert_reconstructed_refusal =
            async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &caller,
                        "get_self_metadata_result",
                        data_value!(),
                    )
                    .await?;
                let mut recovered = settled_oplog(executor, &caller_id).await?;
                // Public history includes both suffixes excluded by the operator reverts.
                recovered.retain(|entry| {
                    !(entry.oplog_index > invocation
                        && entry.oplog_index <= before.last().unwrap().oplog_index
                        || entry.oplog_index > start.oplog_index
                            && entry.oplog_index <= after.last().unwrap().oplog_index)
                });
                let call = recovered.call(start.oplog_index);
                let PublicOplogEntry::Start(retained_start) =
                    &call.start.expect("retained Start").entry
                else {
                    unreachable!();
                };
                assert_eq!(retained_start.denial.as_ref(), Some(&refusal));
                assert_eq!(
                    call.end_response::<HostResponseGolemApiUnit>()?.result,
                    Err(refusal.clone())
                );
                assert_eq!(
                    revert_guest_results(&recovered)?,
                    vec![Err(error.clone())],
                    "recovery must return the refusal to the guest"
                );
                OplogShape::of(&recovered).assert_settled();
                let target_after = settled_oplog(executor, &target_id).await?;
                assert_eq!(target_after, target_before);
                OplogShape::of(&target_after).assert_settled();
                Ok(())
            };
        // Recovery completes the incomplete refusal from its recorded denial.
        executor = executor.restart(Teardown::Drop).await?;
        assert_reconstructed_refusal(&executor).await?;
        // Replay of the completed refusal returns the recorded result.
        executor = executor.restart(Teardown::Drop).await?;
        assert_reconstructed_refusal(&executor).await?;
    }
    Ok(())
}

struct RecordedRevertRefusal {
    caller_component: ComponentDto,
    caller: ParsedAgentKey,
    caller_id: OwnedAgentId,
    target_id: OwnedAgentId,
    target_last_index: OplogIndex,
    start_index: OplogIndex,
    discarded_end: OplogIndex,
    denial: String,
}

/// Records the refusal that a caller got for a missing target before a failed resolution
/// refused every caller: the missing-target backend error, which no caller now gets live.
async fn record_historical_revert_refusal(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    caller_component: ComponentDto,
) -> anyhow::Result<RecordedRevertRefusal> {
    let target = agent_key!("GolemHostApi", "historical-refusal-target");
    let target_id = executor.start_agent(&component.id, target.clone()).await?;
    executor.delete_worker(&target_id).await?;
    let caller = agent_key!("GolemHostApi", "historical-refusal-caller");
    let caller_id = executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;
    let refused = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "revert_last_invocations_result",
            data_value!(target_id.agent_id, 1u64),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(
        refused,
        Err("AgentOperationError::PermissionDenied".to_string())
    );
    let oplog = settled_oplog(&executor, &caller_id).await?;
    OplogShape::of(&oplog).assert_settled();
    let starts = oplog.starts_of("golem::api::revert_worker");
    assert_eq!(starts.len(), 1);
    let start_index = starts[0].oplog_index;
    let discarded_end = oplog.last().unwrap().oplog_index;

    // Recreate the target, so a recovery that resolved the count again would not return the
    // recorded refusal.
    executor.start_agent(&component.id, target.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    let target_oplog = settled_oplog(&executor, &target_id).await?;
    let target_last_index = target_oplog.last().unwrap().oplog_index;
    // The cut keeps the refused invocation running, so the revert starts the caller again in the
    // background. Hold that start after it claims the retained `Start`, so the executor stops
    // before recovery writes an `End` for it.
    let mut recovery = executor.gate_next_replay_access_admission(
        &caller_id.agent_id,
        "golem::api::revert_worker",
        ReplayAdmissionStage::AfterStart,
    );
    executor
        .revert(
            &caller_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: start_index,
            }),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "the start after the revert to claim the retained Start",
        recovery.entered(),
    )
    .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    executor.release().await?;
    drop(recovery);

    // Seed the historical denial only while no executor can cache or write this entry.
    let stored = StoredOplogRows::open(deps, context, &caller_id).await?;
    let rows = stored.rows().await?;
    assert!(
        !decoded_after(&rows, discarded_end.as_u64())
            .iter()
            .any(|(_, entry)| matches!(
                entry,
                OplogEntry::End { start_index: ended, .. } if *ended == start_index
            )),
        "the executor must stop before recovery completes the retained Start"
    );
    let (_, original) = rows
        .into_iter()
        .find(|(index, _)| *index == start_index.as_u64())
        .expect("the retained Start must be stored");
    let mut entry: OplogEntry = decode(&original)?;
    let OplogEntry::Start { denial, .. } = &mut entry else {
        panic!("the retained entry must be Start");
    };
    assert_eq!(denial.as_deref(), Some("agent operation permission denied"));
    let historical_denial = format!("agent {target_id} does not exist");
    *denial = Some(historical_denial.clone());
    let bytes = serialize(&entry).map_err(anyhow::Error::msg)?;
    stored.replace(start_index.as_u64(), &bytes).await?;
    Ok(RecordedRevertRefusal {
        caller_component,
        caller,
        caller_id,
        target_id,
        target_last_index,
        start_index,
        discarded_end,
        denial: historical_denial,
    })
}

#[test]
#[timeout("120s")]
async fn recorded_revert_resolution_refusal_survives_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = EmulatedRegistryService::start().await?;
    let overrides = TestExecutorOverrides::configured(|config| {
        config.oplog.indexed_storage_layers = 1;
        config.oplog.blob_storage_layers = 0;
    })
    .with_registry(&registry);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    registry.add_card(initial_card(&component, "GolemHostApi")?);
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("historical-refusal-caller")
        .without_default_host_permissions("GolemHostApi")
        .store()
        .await?;
    registry.add_card(initial_card(&caller_component, "GolemHostApi")?);
    let refusal =
        record_historical_revert_refusal(deps, &context, executor, component, caller_component)
            .await?;

    // Recovery completes the retained `Start` without `End` from its recorded denial.
    let executor = start_with_overrides(deps, &context, overrides).await?;
    assert_recorded_refusal_returned(&executor, &refusal).await?;
    // Replay of the completed call returns the recorded result.
    let executor = executor.restart(Teardown::Drop).await?;
    assert_recorded_refusal_returned(&executor, &refusal).await?;
    Ok(())
}

/// Invokes the caller of `refusal`, and checks that its retained revert call returned the
/// recorded refusal to the guest without a change to the target.
async fn assert_recorded_refusal_returned(
    executor: &TestWorkerExecutor,
    refusal: &RecordedRevertRefusal,
) -> anyhow::Result<()> {
    executor
        .invoke_and_await_agent(
            &refusal.caller_component,
            &refusal.caller,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    let mut oplog = settled_oplog(executor, &refusal.caller_id).await?;
    // Public history includes the suffix excluded by the operator revert.
    oplog.retain(|entry| {
        entry.oplog_index <= refusal.start_index || entry.oplog_index > refusal.discarded_end
    });
    let call = oplog.call(refusal.start_index);
    let PublicOplogEntry::Start(start) = &call.start.expect("retained Start").entry else {
        unreachable!();
    };
    assert_eq!(start.denial.as_ref(), Some(&refusal.denial));
    assert_eq!(
        call.end_response::<HostResponseGolemApiUnit>()?.result,
        Err(refusal.denial.clone())
    );
    assert_eq!(
        revert_guest_results(&oplog)?,
        vec![Err(format!(
            "AgentOperationError::BackendError({:?})",
            refusal.denial
        ))],
        "recovery must return the recorded text, not the permission denial"
    );
    OplogShape::of(&oplog).assert_settled();
    let target_oplog = settled_oplog(executor, &refusal.target_id).await?;
    assert_eq!(
        target_oplog.last().unwrap().oplog_index,
        refusal.target_last_index
    );
    OplogShape::of(&target_oplog).assert_settled();
    Ok(())
}

/// The results that `revert_last_invocations_result` returned to the guest in these entries.
fn revert_guest_results<'a>(
    entries: impl IntoIterator<Item = &'a PublicOplogEntryWithIndex>,
) -> anyhow::Result<Vec<Result<(), String>>> {
    Ok(entries
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some("revert_last_invocations_result") =>
            {
                let PublicAgentInvocationResult::AgentMethod(output) = &finished.result else {
                    panic!("the revert result must be an agent method result");
                };
                Some(Result::<(), String>::from_value(output.output.value()))
            }
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()?)
}

/// The oplog of `agent_id` once every invocation with a recorded result settled. An invocation
/// can settle after its caller got the result.
pub(crate) async fn settled_oplog(
    executor: &(impl TestDsl + Sync),
    agent_id: &golem_common::model::OwnedAgentId,
) -> anyhow::Result<Vec<golem_common::model::oplog::PublicOplogEntryWithIndex>> {
    poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(50),
        "every finished invocation to settle",
        || async {
            let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            let finished = oplog
                .iter()
                .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .count();
            let settled = oplog
                .iter()
                .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationSettled(_)))
                .count();
            Ok(if finished == settled {
                Ok(oplog)
            } else {
                Err(format!("{finished} finished, {settled} settled"))
            })
        },
    )
    .await
}
