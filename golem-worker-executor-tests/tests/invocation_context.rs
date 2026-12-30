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

//! `golem:agent/invocation-context` answers for the running invocation: its ID and its caller.
//! Exercises the `InvocationContextProbe` agent of the shared `agent_sdk_rust` component.

use crate::Tracing;
use crate::fork::fresh_fork_target;
use crate::non_serial::await_settled;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ForkStreamSlotRequest, InvocationKind, InvocationLifecycleState, fork_stream_slot_response,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentUpdateMode, ParsedAgentKey};
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller, agent_subject_uuid};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentId, AgentStatus, InvocationId, InvocationRequestKey, OwnedAgentId, OwnedInvocationId,
    PromiseId,
};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, poll_until};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_snapshot_recovery_loaded, callers,
    start,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tracing::Instrument;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const PROBE: &str = "InvocationContextProbe";

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Observation {
    invocation_id: Option<String>,
    original: String,
    immediate: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    constructor: Observation,
    constructor_caller: String,
    saved: Option<Observation>,
    loaded: Option<Observation>,
    method: Observation,
    method_caller: String,
}

#[derive(Debug, Deserialize)]
struct PeerReport {
    report: Report,
    triggered: String,
}

/// How often [`await_report_invocation_ids`] reads the oplog again.
const REPORT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often the test checks whether the executor unloaded the suspended agent.
const UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// A Golem account as a caller, and the text the probe prints for its principal.
struct GolemUser {
    caller: Caller,
    text: String,
}

fn golem_user() -> GolemUser {
    let account_id = AccountId::new();
    GolemUser {
        caller: callers::account(account_id),
        text: format!(
            "account (\"{}\",\"account:{}\")",
            callers::GOLEM_ISSUER,
            account_id.0.hyphenated()
        ),
    }
}

/// The JSON report that an invocation returned as a string, parsed.
fn report_as<T: DeserializeOwned>(result: AgentResult) -> anyhow::Result<T> {
    Ok(serde_json::from_str(&result.into_typed::<String>()?)?)
}

/// Asserts that the snapshot save and load of `report` ran outside any invocation, with the
/// agent whose principal text starts with `itself` in both caller roles.
fn assert_runs_as_itself(report: &Report, itself: &str, expect: &str) {
    for observed in [&report.saved, &report.loaded] {
        let observed = observed.as_ref().expect(expect);
        assert_eq!(observed.invocation_id, None);
        assert!(
            observed.original.starts_with(itself),
            "{}",
            observed.original
        );
        assert!(
            observed.immediate.starts_with(itself),
            "{}",
            observed.immediate
        );
    }
}

/// What the probe prints for a caller: both roles and the number of tokens.
fn caller_text(original: &str, immediate: &str) -> String {
    format!("original={original} immediate={immediate} tokens=0")
}

/// The start of the text of an agent principal. The rest is the agent's fingerprint.
fn agent_text_prefix(agent_id: &AgentId) -> String {
    format!(
        "agent (\"{}\",\"agent:{}/",
        callers::GOLEM_ISSUER,
        agent_subject_uuid(agent_id).hyphenated()
    )
}

fn observation(invocation_id: Option<String>, caller: &str) -> Observation {
    Observation {
        invocation_id,
        original: caller.to_string(),
        immediate: caller.to_string(),
    }
}

async fn constructor_invocation_id(
    executor: &(impl TestDsl + Sync),
    agent_id: &OwnedAgentId,
) -> anyhow::Result<String> {
    let fingerprint = executor.get_worker_metadata(agent_id).await?.fingerprint;
    Ok(format!(
        "{}.{}",
        agent_id.agent_id,
        uuid::Uuid::new_v5(&fingerprint.0, b"constructor")
    ))
}

/// A method invocation recorded in the probe's oplog.
struct MethodInvocation {
    /// The index of its `AgentInvocationStarted`.
    start: OplogIndex,
    /// The text form of its invocation ID.
    id: String,
}

/// Every `method` invocation recorded in the probe's oplog, in order.
async fn method_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Vec<MethodInvocation>> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .method_starts(method)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call) => Some(MethodInvocation {
                    start: entry.oplog_index,
                    id: format!("{}.{}", agent_id.agent_id, call.invocation_id),
                }),
                _ => None,
            },
            _ => None,
        })
        .collect())
}

/// The text form of every `report` invocation recorded in the probe's oplog, in order.
async fn report_invocation_ids(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<Vec<String>> {
    Ok(method_invocations(executor, agent_id, "report")
        .await?
        .into_iter()
        .map(|invocation| invocation.id)
        .collect())
}

/// Waits until the probe's oplog records `count` started `report` invocations.
async fn await_report_invocation_ids(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    count: usize,
) -> anyhow::Result<Vec<String>> {
    poll_until(
        SETTLE_TIMEOUT,
        REPORT_POLL_INTERVAL,
        format!("{count} report invocations"),
        || async {
            let ids = report_invocation_ids(executor, agent_id).await?;
            Ok(if ids.len() >= count {
                Ok(ids)
            } else {
                Err(format!("found {ids:?}"))
            })
        },
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn invocation_context_answers_with_the_running_invocation_and_its_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let creator = golem_user();
    let user = golem_user();
    let callee_name = format!("callee-{}", context.redis_prefix());
    let callee = agent_key!(PROBE, callee_name.clone());
    let probes = ProbePair {
        caller: agent_key!(PROBE, format!("caller-{}", context.redis_prefix())),
        callee_id: executor.keyed_agent_id(component.environment_id, &callee)?,
        callee_name,
    };

    let first = each_invocation_reads_its_own_id_and_caller(
        &executor, &component, &probes, &creator, &user,
    )
    .await?;
    a_peer_sees_the_user_and_the_calling_agent(&executor, &component, &probes, &first, &user)
        .await?;
    let successor =
        a_recreated_agent_has_a_new_constructor(&executor, &component, &probes, &first).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    cold_invocation_reads_see_only_the_successor(&executor, &first, &successor).await
}

/// The calling probe and the probe it calls over RPC.
struct ProbePair {
    caller: ParsedAgentKey,
    callee_name: String,
    callee_id: OwnedAgentId,
}

/// The calling probe as its first two invocations found it.
struct FirstIncarnation {
    caller_id: OwnedAgentId,
    constructor_id: String,
}

/// The constructor invocation of the calling probe after it was deleted and created again.
struct Successor {
    constructor_id: String,
}

/// The creator and then the user invoke `report`: each invocation reads its own ID and its own
/// caller, and the constructor observation keeps the creator.
async fn each_invocation_reads_its_own_id_and_caller(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    probes: &ProbePair,
    creator: &GolemUser,
    user: &GolemUser,
) -> anyhow::Result<FirstIncarnation> {
    let first = executor
        .invoke_and_await_agent_as_caller(
            component,
            &probes.caller,
            creator.caller.clone(),
            "report",
            data_value!(),
        )
        .await?;
    let caller_id = first.agent_id().clone();
    let report: Report = report_as(first)?;
    let caller_reports = report_invocation_ids(executor, &caller_id).await?;
    assert_eq!(caller_reports.len(), 1);
    let constructor_id = constructor_invocation_id(executor, &caller_id).await?;
    assert_eq!(
        report.constructor,
        observation(Some(constructor_id.clone()), &creator.text),
        "the constructor sees its incarnation-bound invocation ID and its creator"
    );
    assert_eq!(
        report.method,
        observation(Some(caller_reports[0].clone()), &creator.text)
    );
    assert_eq!(report.saved, None);
    assert_eq!(report.loaded, None);

    let second: Report = report_as(
        executor
            .invoke_and_await_agent_as_caller(
                component,
                &probes.caller,
                user.caller.clone(),
                "report",
                data_value!(),
            )
            .await?,
    )?;
    let caller_reports = report_invocation_ids(executor, &caller_id).await?;
    assert_eq!(caller_reports.len(), 2);
    assert_ne!(caller_reports[0], caller_reports[1]);
    assert_eq!(
        second.method,
        observation(Some(caller_reports[1].clone()), &user.text),
        "each invocation reads its own ID and its own caller"
    );
    assert_eq!(
        second.constructor,
        observation(Some(constructor_id.clone()), &creator.text),
        "the constructor observation keeps the creator"
    );
    assert_eq!(second.method_caller, caller_text(&user.text, &user.text));
    assert_eq!(
        second.constructor_caller,
        caller_text(&creator.text, &creator.text)
    );
    Ok(FirstIncarnation {
        caller_id,
        constructor_id,
    })
}

/// The caller asks the callee for its report: the callee keeps the user as the original caller
/// and sees the calling agent as the immediate caller, and records that caller for its creation,
/// the awaited call and the triggered call.
async fn a_peer_sees_the_user_and_the_calling_agent(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    probes: &ProbePair,
    first: &FirstIncarnation,
    user: &GolemUser,
) -> anyhow::Result<()> {
    let caller_id = &first.caller_id;
    let callee_id = &probes.callee_id;
    let peer: PeerReport = report_as(
        executor
            .invoke_and_await_agent_as_caller(
                component,
                &probes.caller,
                user.caller.clone(),
                "report_of_peer",
                data_value!(probes.callee_name.clone()),
            )
            .await?,
    )?;
    let peer_report = peer.report;
    let callee_reports = await_report_invocation_ids(executor, callee_id, 2).await?;
    assert_eq!(callee_reports.len(), 2);
    assert_eq!(
        peer.triggered, callee_reports[1],
        "the caller's invocation metadata names the callee's invocation"
    );
    // The peer keeps the user as the original caller and sees the calling agent as the immediate
    // caller, in its constructor (create on demand) and in its method.
    let agent_prefix = agent_text_prefix(&caller_id.agent_id);
    for observed in [&peer_report.constructor, &peer_report.method] {
        assert_eq!(observed.original, user.text);
        assert!(
            observed.immediate.starts_with(&agent_prefix),
            "{} is not {agent_prefix}",
            observed.immediate
        );
    }
    assert_eq!(
        peer_report.constructor.invocation_id,
        Some(constructor_invocation_id(executor, callee_id).await?)
    );
    assert_eq!(
        peer_report.method.invocation_id,
        Some(callee_reports[0].clone())
    );
    assert!(
        peer_report
            .method_caller
            .starts_with(&format!("original={} immediate={agent_prefix}", user.text))
            && peer_report.method_caller.ends_with(" tokens=0"),
        "{}",
        peer_report.method_caller
    );

    // The peer recorded the same caller for its creation, the awaited call and the triggered
    // call: the user, and the calling agent as it is.
    let calling_agent = callers::agent_in(
        caller_id.agent_id,
        probes.caller.agent_type.clone(),
        executor.get_worker_metadata(caller_id).await?.fingerprint,
        component.environment_id,
    )
    .immediate;
    let expected = Caller {
        immediate: calling_agent,
        ..user.caller.clone()
    };
    let recorded = executor.recorded_callers(&callee_id.agent_id).await;
    let count = |wanted: &str| recorded.iter().filter(|(name, _)| name == wanted).count();
    assert_eq!(count("create"), 1, "{recorded:?}");
    assert_eq!(count("report"), 2, "{recorded:?}");
    for (name, recorded) in recorded {
        assert_eq!(recorded, expected, "{name}");
    }
    Ok(())
}

/// Deletes the calling probe and creates it again as a new creator: the successor has a new
/// constructor invocation, and the deleted incarnation's constructor does not resolve on it.
async fn a_recreated_agent_has_a_new_constructor(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    probes: &ProbePair,
    first: &FirstIncarnation,
) -> anyhow::Result<Successor> {
    let caller_id = &first.caller_id;
    let old_id = first
        .constructor_id
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;
    executor.delete_worker(caller_id).await?;
    let new_creator = golem_user();
    let recreated = executor
        .invoke_and_await_agent_as_caller(
            component,
            &probes.caller,
            new_creator.caller,
            "report",
            data_value!(),
        )
        .await?;
    assert_eq!(recreated.agent_id(), caller_id);
    let recreated: Report = report_as(recreated)?;
    let new_constructor_id = constructor_invocation_id(executor, caller_id).await?;
    assert_ne!(first.constructor_id, new_constructor_id);
    assert_eq!(
        recreated.constructor,
        observation(Some(new_constructor_id.clone()), &new_creator.text)
    );
    assert!(
        executor
            .get_invocation(&caller_id.agent_id, caller_id.environment_id, old_id.id())
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .is_none(),
        "the deleted incarnation's constructor must not resolve on its successor"
    );
    Ok(Successor {
        constructor_id: new_constructor_id,
    })
}

/// After a restart, the successor's constructor is readable cold as a completed constructor,
/// the deleted incarnation's is not, and the reads do not activate the guest.
async fn cold_invocation_reads_see_only_the_successor(
    executor: &TestWorkerExecutor,
    first: &FirstIncarnation,
    successor: &Successor,
) -> anyhow::Result<()> {
    let caller_id = &first.caller_id;
    let old_id = first
        .constructor_id
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;
    assert!(!executor.worker_is_cached(caller_id).await);
    let new_id = successor
        .constructor_id
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;
    let new_constructor = executor
        .get_invocation(&caller_id.agent_id, caller_id.environment_id, new_id.id())
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the successor constructor is readable cold");
    assert_eq!(new_constructor.kind, InvocationKind::Constructor as i32);
    assert_eq!(
        new_constructor.state,
        InvocationLifecycleState::Completed as i32
    );
    assert!(
        executor
            .get_invocation(&caller_id.agent_id, caller_id.environment_id, old_id.id())
            .await?
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .is_none()
    );
    assert!(
        !executor.worker_is_loaded(caller_id).await,
        "cold invocation reads do not activate the guest"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_save_and_load_see_no_invocation_and_the_agent_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_rust,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let creator = golem_user();
    let user = golem_user();
    let probe = agent_key!(PROBE, format!("snapshot-{}", context.redis_prefix()));
    let mut probe_id = None;
    for round in 0..3 {
        let result = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &probe,
                if round == 0 {
                    creator.caller.clone()
                } else {
                    user.caller.clone()
                },
                "report",
                data_value!(),
            )
            .await?;
        probe_id = Some(result.agent_id().clone());
    }
    let probe_id = probe_id.expect("the probe was invoked");
    let oplog = executor.get_oplog(&probe_id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog.snapshot_indexes().is_empty(),
        "the snapshot policy should have saved a snapshot"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&probe_id).await?;
    executor.resume(&probe_id, false).await?;
    executor
        .wait_for_status(&probe_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    let report: Report = report_as(
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &probe,
                user.caller,
                "report",
                data_value!(),
            )
            .await?,
    )?;
    assert_snapshot_recovery_loaded(&mut events).await;

    let itself = agent_text_prefix(&probe_id.agent_id);
    assert_eq!(
        report.constructor,
        observation(
            Some(constructor_invocation_id(&executor, &probe_id).await?),
            &creator.text
        )
    );
    assert_eq!(
        report.constructor_caller,
        caller_text(&creator.text, &creator.text)
    );
    assert_eq!(report.method_caller, caller_text(&user.text, &user.text));
    assert_runs_as_itself(&report, &itself, "the snapshot callbacks are observed");
    let reports = report_invocation_ids(&executor, &probe_id).await?;
    assert_eq!(
        report.method,
        observation(reports.last().cloned(), &user.text)
    );

    drop(executor);
    Ok(())
}

/// A manual update saves a snapshot on the old revision and loads it on the new one. Both run
/// outside any invocation, with the agent itself in both roles.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn manual_update_save_and_load_see_no_invocation_and_the_agent_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let user = golem_user();
    let probe = agent_key!(PROBE, format!("manual-update-{}", context.redis_prefix()));
    let probe_id = executor.start_agent(&component.id, probe.clone()).await?;

    let updated = executor
        .update_component(&component.id, "golem_it_agent_sdk_rust_release")
        .await?;
    executor
        .manual_update_worker(&probe_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&probe_id, updated.revision, SETTLE_TIMEOUT)
        .await?;

    let report: Report = report_as(
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &probe,
                user.caller,
                "report",
                data_value!(),
            )
            .await?,
    )?;

    let itself = agent_text_prefix(&probe_id.agent_id);
    assert_runs_as_itself(&report, &itself, "the update runs both snapshot callbacks");
    assert_eq!(report.method_caller, caller_text(&user.text, &user.text));

    drop(executor);
    Ok(())
}

/// A manual update runs its snapshot save and load as the agent itself, with no invocation. The
/// account that requested the update is recorded in the update's entries, never as the caller of
/// either snapshot call.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_update_snapshots_run_as_the_agent_and_record_the_requester(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let user = golem_user().caller;
    let requester = golem_user();
    let probe = agent_key!(PROBE, format!("update-{}", context.redis_prefix()));
    let probe_id = executor
        .invoke_and_await_agent_as_caller(&component, &probe, user.clone(), "report", data_value!())
        .await?
        .agent_id()
        .clone();
    // The next revision is the same probe, so its load hook reads what the save hook wrote.
    let target = executor
        .update_component(&component.id, "golem_it_agent_sdk_rust_release")
        .await?;
    let attempt = executor
        .update_worker_as_caller(
            &probe_id,
            AgentUpdateMode::Manual,
            target.revision,
            false,
            requester.caller.clone(),
        )
        .await?;
    executor
        .wait_for_component_revision(&probe_id, target.revision, SETTLE_TIMEOUT)
        .await?;

    let report: Report = report_as(
        executor
            .invoke_and_await_agent_as_caller(&component, &probe, user, "report", data_value!())
            .await?,
    )?;
    let itself = agent_text_prefix(&probe_id.agent_id);
    for observed in [&report.saved, &report.loaded] {
        let observed = observed
            .as_ref()
            .expect("the update runs the snapshot callbacks");
        assert_eq!(observed.invocation_id, None);
        for role in [&observed.original, &observed.immediate] {
            assert!(role.starts_with(&itself), "{role}");
            assert_ne!(role, &requester.text);
        }
    }

    let expected = PublicCaller::new(&requester.caller, ClaimVisibility::Hidden);
    let requesters = executor
        .get_oplog(&probe_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::PendingUpdate(params) => {
                Some((params.update_attempt_index, params.requester))
            }
            PublicOplogEntry::PendingAgentInvocation(params) => match params.invocation {
                PublicAgentInvocation::ManualUpdate(manual) => {
                    Some((entry.oplog_index, manual.requester))
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requesters,
        vec![(attempt, expected.clone()), (attempt, expected)]
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn executor_refuses_an_invocation_with_no_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let probe = agent_key!(PROBE, format!("no-caller-{}", context.redis_prefix()));
    let probe_id = executor.start_agent(&component.id, probe.clone()).await?;
    let oplog_before = executor.oplog_max_index(&probe_id).await?;

    let method_parameters: ProtoSchemaValue = data_value!()
        .into_parts()
        .1
        .try_into()
        .map_err(anyhow::Error::msg)?;
    let error = executor
        .invoke_agent_session({
            let mut start = executor
                .invocation(&component, "report")
                .on_agent(&probe_id)
                .build()?;
            start.idempotency_key = None;
            start.input = Some(method_parameters);
            start.caller = None;
            start.request_key = Some(InvocationRequestKey::external(None, None).into());
            start
        })
        .await
        .expect_err("an invocation without a caller must be refused");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvalidRequest { details } if details == "caller is missing",
        "unexpected refusal"
    );

    let oplog = executor.get_oplog(&probe_id, oplog_before).await?;
    no_invocation_started_after(&oplog, oplog_before).check();

    drop(executor);
    Ok(())
}

/// No `AgentInvocationStarted` has an oplog index greater than `index`.
fn no_invocation_started_after(
    oplog: &[PublicOplogEntryWithIndex],
    index: OplogIndex,
) -> OplogRules<'_> {
    OplogRules::of(oplog).count_indexed(
        format!("AgentInvocationStarted after {index}"),
        Count::exactly(0),
        move |entry| {
            entry.oplog_index > index
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
        },
    )
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn slot_fork_refuses_a_missing_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let source = agent_key!(PROBE, format!("fork-source-{}", context.redis_prefix()));
    let source_id = executor.start_agent(&component.id, source).await?;
    let target_id = fresh_fork_target(&source_id);

    let response = executor
        .client
        .clone()
        .fork_stream_slot(ForkStreamSlotRequest {
            source_agent_id: Some(source_id.agent_id.into()),
            target_agent_id: Some(target_id.agent_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            session: Uuid::new_v4().to_string(),
            caller: None,
            ..Default::default()
        })
        .await?
        .into_inner();
    let Some(fork_stream_slot_response::Result::Failure(failure)) = response.result else {
        panic!("a slot fork without a caller must fail, got {response:?}");
    };
    let error = WorkerExecutorError::try_from(failure).map_err(anyhow::Error::msg)?;
    assert!(
        matches!(&error, WorkerExecutorError::InvalidRequest { details } if details == "caller is missing"),
        "unexpected failure: {error:?}"
    );

    drop(executor);
    Ok(())
}

/// The index and the anchor of each recorded `generate_idempotency-key` call, in order.
fn idempotency_key_starts(
    oplog: &[PublicOplogEntryWithIndex],
) -> Vec<(OplogIndex, Option<OplogIndex>)> {
    oplog
        .starts_of("golem::api::generate_idempotency-key")
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => {
                Some((entry.oplog_index, params.invocation_id.map(|id| id.anchor)))
            }
            _ => None,
        })
        .collect()
}

/// The invocation ID of the method invocation whose `AgentInvocationStarted` is at `start`.
fn invocation_id_at(
    oplog: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
) -> Option<InvocationId> {
    oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationStarted(params) if entry.oplog_index == start => {
            match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call) => Some(call.invocation_id),
                _ => None,
            }
        }
        _ => None,
    })
}

/// The index of the `AgentInvocationFinished` of the method invocation whose
/// `AgentInvocationStarted` is at `start`.
fn finished_of(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Option<OplogIndex> {
    let invocation_id = invocation_id_at(oplog, start)?;
    oplog
        .iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(params)
                    if params.invocation_id == invocation_id
            )
        })
        .map(|entry| entry.oplog_index)
}

/// The index of the `AgentInvocationSettled` of the method invocation whose
/// `AgentInvocationStarted` is at `start`.
fn settled_of(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Option<OplogIndex> {
    let invocation_id = invocation_id_at(oplog, start)?;
    oplog
        .iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params)
                    if params.invocation_id == invocation_id
            )
        })
        .map(|entry| entry.oplog_index)
}

/// Invokes `method` on a fresh probe twice, as two different callers. Each invocation spawns
/// a guest future that makes a durable call and observes the invocation context; `reports`
/// returns the observations, and so does `method` itself when `returns_observation` is set.
/// Checks that each future reads the ID and the caller of the method it ran in, that its
/// durable call is numbered under that invocation and recorded before the background work of the
/// invocation settles, and after the invocation's result when the future observes after the
/// method returned (`returns_observation` unset), and that a real restart replays the same
/// observations and calls.
async fn check_spawned_futures_read_their_method_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
    method: &str,
    reports: &str,
    returns_observation: bool,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let creator = golem_user();
    let user = golem_user();
    let probe = agent_key!(PROBE, format!("{method}-{}", context.redis_prefix()));
    let probe_id = executor.start_agent(&component.id, probe.clone()).await?;

    let mut returned = Vec::new();
    for caller in [creator.caller.clone(), user.caller.clone()] {
        let result = executor
            .invoke_and_await_agent_as_caller(&component, &probe, caller, method, data_value!())
            .await?;
        if returns_observation {
            returned.push(report_as::<Observation>(result)?);
        }
    }
    let live: Vec<Observation> = report_as(
        executor
            .invoke_and_await_agent(&component, &probe, reports, data_value!())
            .await?,
    )?;
    if returns_observation {
        assert_eq!(
            returned, live,
            "the method returns the observation it keeps"
        );
    }
    let invocations = method_invocations(&executor, &probe_id, method).await?;
    assert_eq!(invocations.len(), 2);
    assert_eq!(
        live,
        vec![
            observation(Some(invocations[0].id.clone()), &creator.text),
            observation(Some(invocations[1].id.clone()), &user.text),
        ],
        "a spawned future reads the ID and the caller of the method it ran in"
    );
    let oplog = executor.get_oplog(&probe_id, OplogIndex::INITIAL).await?;
    let starts = idempotency_key_starts(&oplog);
    assert_eq!(
        starts.iter().map(|(_, anchor)| *anchor).collect::<Vec<_>>(),
        vec![Some(invocations[0].start), Some(invocations[1].start)],
        "the durable calls of a spawned future are numbered under the method's invocation"
    );
    for ((start, _), invocation) in starts.iter().zip(&invocations) {
        let settled = settled_of(&oplog, invocation.start)
            .expect("the background work of each invocation of the method should settle");
        assert!(
            start < &settled,
            "the durable call at {start} should be recorded before its invocation settles at {settled}"
        );
        if !returns_observation {
            let finished = finished_of(&oplog, invocation.start)
                .expect("each invocation of the method should record its result");
            assert!(
                start > &finished,
                "the durable call at {start} should be recorded after the result at {finished}"
            );
        }
    }
    assert!(
        oplog.snapshot_indexes().is_empty(),
        "recovery must replay the invocations, not load a snapshot"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<Observation> = report_as(
        executor
            .invoke_and_await_agent(&component, &probe, reports, data_value!())
            .await?,
    )?;
    assert_eq!(
        replayed, live,
        "replay reads the same IDs and callers as the live run"
    );
    let oplog = executor.get_oplog(&probe_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        idempotency_key_starts(&oplog),
        starts,
        "replay claims the recorded calls instead of making new ones"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_spawned_guest_future_reads_its_method_invocation_live_and_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_spawned_futures_read_their_method_invocation(
        last_unique_id,
        deps,
        agent_sdk_rust,
        "report_from_spawned_future",
        "spawned_future_reports",
        true,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn background_work_after_the_method_returns_reads_its_invocation_live_and_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_spawned_futures_read_their_method_invocation(
        last_unique_id,
        deps,
        agent_sdk_rust,
        "observe_after_return",
        "after_return_reports",
        false,
    )
    .await
}

/// A promise completes while an invocation waits for it, after the executor unloaded the agent.
/// The resumed invocation still has the caller of the request that started it: Golem wakes the
/// agent itself, and the request that completes the promise has another caller.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_promise_wake_up_keeps_the_caller_of_the_waiting_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The executor checks a blocked guest for suspension at this interval. The default interval
    // equals the wait for the suspended status below.
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let waiter = golem_user();
    let probe = agent_key!(PROBE, format!("promise-{}", context.redis_prefix()));
    let agent_id = executor.start_agent(&component.id, probe.clone()).await?;

    let promise = executor
        .invoke_and_await_agent(&component, &probe, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let waiting = tokio::spawn({
        let (executor, component, probe) = (executor.clone(), component.clone(), probe.clone());
        let params = data_value!(promise.clone());
        let waiter = waiter.caller;
        async move {
            executor
                .invoke_and_await_agent_as_caller(
                    &component,
                    &probe,
                    waiter,
                    "caller_around_promise",
                    params,
                )
                .await
        }
        .in_current_span()
    });
    executor
        .wait_for_status(&agent_id, AgentStatus::Suspended, GATE_TIMEOUT)
        .await?;
    poll_until(
        GATE_TIMEOUT,
        UNLOAD_POLL_INTERVAL,
        "the suspended agent to unload",
        || async {
            Ok(if executor.worker_is_loaded(&agent_id).await {
                Err("the agent is loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    executor
        .complete_promise(&context.default_environment_id, &promise, vec![1])
        .await?;

    let observed: Vec<String> = waiting.await??.into_typed()?;
    let expected = caller_text(&waiter.text, &waiter.text);
    assert_eq!(
        observed,
        vec![expected.clone(), expected],
        "the caller before the wait and after the wake-up is the caller of the waiting request"
    );
    Ok(())
}

/// Bob's invocation starts a span and passes it to a task of Alice's settled invocation, which ends
/// it. The span ends for both: Bob's current span is the outer one again, and his next span is a
/// child of that. The current span of the task and the context that Bob captured before stay. A
/// real restart replays the same.
async fn check_a_shared_span_ends_for_its_creator(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    finish: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_key!("SharedSpan", "shared-span");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "leave_span_ender", data_value!(finish))
        .await?;
    await_settled(&executor, &worker, "leave_span_ender").await?;

    let checks: Vec<(String, bool)> = executor
        .invoke_and_await_typed(&component, &agent, "share_span", data_value!())
        .await?;
    let expected = [
        "the task keeps its own current span",
        "the current span is the outer one",
        "a new span is a child of the outer one",
        "the captured context keeps the ended span",
    ]
    .map(|check| (check.to_string(), true))
    .to_vec();
    assert_eq!(checks, expected);

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<(String, bool)> = executor
        .invoke_and_await_typed(&component, &agent, "span_checks", data_value!())
        .await?;
    assert_eq!(replayed, expected, "the replay ends the span the same way");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_span_that_a_task_of_a_settled_invocation_finishes_ends_for_its_creator(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_a_shared_span_ends_for_its_creator(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_span_that_a_task_of_a_settled_invocation_drops_ends_for_its_creator(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_a_shared_span_ends_for_its_creator(last_unique_id, deps, host_api_tests, false).await
}

/// Bob's invocation creates an RPC client, keeps it in the agent and wakes a task of Alice's settled
/// invocation, which schedules a call through it. The client's span is not in the context of
/// Alice's invocation, and the target accepts the call. A restart replays the same.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_task_of_a_settled_invocation_schedules_through_a_client_of_another_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", "schedule-kept");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "leave_worker",
            data_value!("schedule-kept", ""),
        )
        .await?;
    await_settled(&executor, &worker, "leave_worker").await?;

    let woken: u64 = executor
        .invoke_and_await_typed(
            &component,
            &agent,
            "keep_client_and_wake",
            data_value!("schedule-kept-target"),
        )
        .await?;
    assert_eq!(woken, 1);
    let reports: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(reports, ["scheduled=true"]);

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_typed(&component, &agent, "probe_reports", data_value!())
        .await?;
    assert_eq!(replayed, ["scheduled=true"]);
    Ok(())
}

/// An invocation calls its own agent in a span, so the nested invocation inherits that span. The end
/// of the nested invocation leaves the span to its owner: it stays current and usable until the
/// owner ends it.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_nested_invocation_leaves_the_span_that_it_inherited_to_its_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_key!("SharedSpan", "inherited-span");
    executor.start_agent(&component.id, agent.clone()).await?;

    let checks: Vec<(String, bool)> = executor
        .invoke_and_await_typed(&component, &agent, "call_self_in_span", data_value!())
        .await?;
    let expected = [
        "the nested invocation inherits the span",
        "the nested invocation inherits the span",
        "the span stays current",
        "the span takes an attribute",
        "the outer span is current after the end of the span",
    ]
    .map(|check| (check.to_string(), true))
    .to_vec();
    assert_eq!(checks, expected);
    Ok(())
}
