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

//! The timelines of an agent and of an invocation (7.5 Rules 4 and 9), which the CLI core builds
//! from oplog pages of the worker service.

use crate::Tracing;
use golem_cli::timeline::{
    InvocationPhase, TimelineEntry, TimelineEvent, TimelinePage, read_timeline_page,
};
use golem_client::api::{AgentClient, InvocationClient, WorkerClientLive};
use golem_client::model::{AgentInvocationMode, AgentInvocationRequest, InvocationState};
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{IdempotencyKey, InvocationId, OwnedInvocationId, PromiseId};
use golem_common::schema::ExternalSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

/// How long the test waits for an invocation to reach a recorded step.
const WAIT: Duration = Duration::from_secs(60);
/// The size of a timeline page. It is small, so that the timeline reads the record that numbers
/// a call from an earlier page.
const PAGE_SIZE: u64 = 3;
/// How long the background work of `leave_waiter` waits on its timer once woken.
const TIMER_MILLIS: u64 = 100;

/// The invocation ID of the invocation of `method` that the oplog accepted or started.
fn invocation_of(oplog: &[PublicOplogEntryWithIndex], method: &str) -> Option<InvocationId> {
    oplog.iter().find_map(|entry| {
        let invocation = match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => &params.invocation,
            PublicOplogEntry::PendingAgentInvocation(params) => &params.invocation,
            _ => return None,
        };
        match invocation {
            PublicAgentInvocation::AgentMethodInvocation(call) if call.method_name == method => {
                Some(call.invocation_id)
            }
            _ => None,
        }
    })
}

/// Every page of the timeline, followed by its cursors.
async fn whole_timeline(
    client: &WorkerClientLive,
    agent_id: &OwnedAgentId,
    invocation: Option<InvocationId>,
) -> anyhow::Result<Vec<TimelineEntry>> {
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
        let TimelinePage {
            entries: page,
            cursor: next,
            ..
        } = read_timeline_page(
            client,
            &agent_id.environment_id,
            &agent_id.agent_id,
            invocation,
            cursor.as_ref(),
            PAGE_SIZE,
        )
        .await?;
        entries.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok(entries),
        }
    }
}

/// What an entry shows, without its index and timestamp: the kind, then the phase and operation
/// of an invocation step, the function of a wait or a call, or the action of a control.
fn shown(entry: &TimelineEntry) -> String {
    match &entry.event {
        TimelineEvent::Invocation {
            phase, operation, ..
        } => {
            let phase = serde_json::to_value(phase).unwrap();
            match operation {
                Some(operation) => format!("{} {operation}", phase.as_str().unwrap()),
                None => phase.as_str().unwrap().to_string(),
            }
        }
        TimelineEvent::Wait { function, .. } => format!("wait {function}"),
        TimelineEvent::Call { function, .. } => format!("call {function}"),
        TimelineEvent::RejectedCall { function, .. } => format!("rejected call {function}"),
        TimelineEvent::Control { action, .. } => format!("control {action}"),
        TimelineEvent::Error { error } => format!("error {error}"),
    }
}

/// The agent that the test drives, with the IDs of its invocations.
struct Invocations {
    /// `add_when_released`: starts first and waits for a promise until the end.
    waiting: InvocationId,
    /// `leave_waiter`: starts while `waiting` waits, waits on a short timer, returns, and leaves
    /// background work that waits on a timer after `waking` started.
    leaving: InvocationId,
    /// `wake_waiters`: wakes the background work of `leaving`.
    waking: InvocationId,
    /// `add_when_released`, scheduled for later and cancelled.
    cancelled: InvocationId,
}

/// The timeline of an agent with two overlapping invocations and a control shows each in order
/// with its invocation, its actor and its outcome. The calls of an invocation keep its ID when
/// later invocations started before them, and a control keeps the principal that asked for it.
///
/// Pending GOL-1384: webhook deliveries that end buffered, waiting behind a closed gate, removed
/// by age and failed, each with its webhook ID and outcome. The executor records no webhook
/// delivery before the webhook switch.
///
/// Pending GOL-1236: session attach, detach and takeover records, which the executor does not
/// record yet.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn the_timeline_of_an_agent_shows_overlapping_invocations_and_a_control_in_order(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .unique()
        .store()
        .await?;
    let agent = agent_key!("SharedTally", "timeline");
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;
    let release = user
        .invoke_and_await_agent(&component, &agent, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;

    // `waiting` starts and waits for the release; `leaving` and `waking` start while it waits.
    user.invoke_agent(
        &component,
        &agent,
        "add_when_released",
        data_value!(Some(release.clone()), 2u64),
    )
    .await?;
    user.wait_for_oplog(&agent_id, WAIT, "add_when_released to wait", |oplog| {
        invocation_of(oplog, "add_when_released").is_some()
            && oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::api::get_promise_result")
            })
    })
    .await?;
    let left = user
        .invoke_and_await_agent(
            &component,
            &agent,
            "leave_waiter",
            data_value!(TIMER_MILLIS, 1u64),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(left, "returned");
    let woken = user
        .invoke_and_await_agent(&component, &agent, "wake_waiters", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(woken, 1);
    user.wait_for_oplog(
        &agent_id,
        WAIT,
        "the background work of leave_waiter to settle",
        |oplog| {
            let leaving = invocation_of(oplog, "leave_waiter");
            oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(settled)
                    if Some(settled.invocation_id) == leaving)
            })
        },
    )
    .await?;

    // A scheduled invocation, cancelled by the user before it starts.
    let cancelled_key = IdempotencyKey::fresh();
    user.deps
        .worker_service()
        .agent_http_client(&user.token)
        .await
        .invoke_agent(
            &env.id.0,
            &agent.agent_type.0,
            Some(&cancelled_key.value),
            &AgentInvocationRequest {
                agent_id: Some(agent_id.agent_id.0),
                parameters: None,
                method: "add_when_released".to_string(),
                method_parameters: ExternalSchemaValue::try_from(
                    data_value!(None::<PromiseId>, 4u64).into_parts().1,
                )
                .map_err(anyhow::Error::msg)?,
                mode: AgentInvocationMode::Schedule,
                schedule_at: Some(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1)),
                expected_fingerprint: None,
            },
        )
        .await?;
    let invocation_client = user
        .deps
        .worker_service()
        .invocation_http_client(&user.token)
        .await;
    let scheduled = invocation_client
        .lookup_invocations(
            &env.id.0,
            Some(&agent_id.agent_id.0),
            None,
            None,
            None,
            &cancelled_key.value,
        )
        .await?
        .invocations
        .remove(0);
    let cancelled = invocation_client
        .cancel_invocation(&env.id.0, &scheduled.invocation_id)
        .await?;
    assert_eq!(cancelled.state, InvocationState::Cancelled);

    // The release ends `waiting`.
    user.complete_promise(&env.id, &release, vec![1]).await?;
    let oplog = user
        .wait_for_oplog(&agent_id, WAIT, "add_when_released to settle", |oplog| {
            let waiting = invocation_of(oplog, "add_when_released");
            oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(settled)
                    if Some(settled.invocation_id) == waiting)
            })
        })
        .await?;
    let invocations = Invocations {
        waiting: invocation_of(&oplog, "add_when_released").unwrap(),
        leaving: invocation_of(&oplog, "leave_waiter").unwrap(),
        waking: invocation_of(&oplog, "wake_waiters").unwrap(),
        cancelled: scheduled
            .invocation_id
            .parse::<OwnedInvocationId>()
            .map_err(anyhow::Error::msg)?
            .id(),
    };

    let client = user
        .deps
        .worker_service()
        .worker_http_client(&user.token)
        .await;
    let timeline = whole_timeline(&client, &agent_id, None).await?;

    check_order(&timeline);
    check_invocations(&timeline, &agent_id, &invocations);
    check_overlap(&timeline, &agent_id, &invocations);
    check_actors(
        &timeline,
        &agent_id,
        &invocations,
        &user.account_id.0.to_string(),
    )?;
    for invocation in [invocations.leaving, invocations.cancelled] {
        assert_eq!(
            whole_timeline(&client, &agent_id, Some(invocation)).await?,
            of(&timeline, &agent_id, invocation),
            "the timeline of an invocation is its part of the agent's timeline"
        );
    }
    Ok(())
}

/// The entries of the timeline of `invocation`.
fn of(
    timeline: &[TimelineEntry],
    agent_id: &OwnedAgentId,
    invocation: InvocationId,
) -> Vec<TimelineEntry> {
    let reference = OwnedInvocationId::new(agent_id.agent_id, invocation).to_string();
    timeline
        .iter()
        .filter(|entry| entry.invocation_id.as_deref() == Some(reference.as_str()))
        .cloned()
        .collect()
}

/// The position in the timeline of the entry of `invocation` that shows `what`.
fn position(
    timeline: &[TimelineEntry],
    agent_id: &OwnedAgentId,
    invocation: InvocationId,
    what: &str,
) -> usize {
    let reference = OwnedInvocationId::new(agent_id.agent_id, invocation).to_string();
    timeline
        .iter()
        .position(|entry| {
            entry.invocation_id.as_deref() == Some(reference.as_str()) && shown(entry) == what
        })
        .unwrap_or_else(|| panic!("no `{what}` of {invocation} in {timeline:#?}"))
}

/// The entries are in oplog order, and their timestamps do not go back.
fn check_order(timeline: &[TimelineEntry]) {
    for pair in timeline.windows(2) {
        assert!(
            pair[0].oplog_index < pair[1].oplog_index,
            "out of order: {pair:#?}"
        );
        assert!(
            pair[0].timestamp <= pair[1].timestamp,
            "a timestamp goes back: {pair:#?}"
        );
    }
}

/// Each invocation shows its steps, waits and controls, with its own ID.
fn check_invocations(
    timeline: &[TimelineEntry],
    agent_id: &OwnedAgentId,
    invocations: &Invocations,
) {
    let steps = |invocation| {
        of(timeline, agent_id, invocation)
            .iter()
            .map(shown)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        steps(invocations.waiting),
        [
            "pending add_when_released",
            "started add_when_released",
            "wait golem::api::get_promise_result",
            "finished",
            "settled",
        ]
    );
    assert_eq!(
        steps(invocations.leaving),
        [
            "pending leave_waiter",
            "started leave_waiter",
            "wait clocks::monotonic-clock::wait-for",
            "finished",
            "wait clocks::monotonic-clock::wait-for",
            "settled",
        ]
    );
    assert_eq!(
        steps(invocations.waking),
        [
            "pending wake_waiters",
            "started wake_waiters",
            "finished",
            "settled",
        ]
    );
    assert_eq!(
        steps(invocations.cancelled),
        ["scheduled add_when_released", "control cancel-invocation",]
    );
}

/// The invocations overlap: `leaving` and `waking` start while `waiting` waits, and the timer
/// wait of `leaving` starts after `waking` started. A timeline that gave a call to the newest
/// or to the oldest running invocation would give that wait to `waking` or to `waiting`.
fn check_overlap(timeline: &[TimelineEntry], agent_id: &OwnedAgentId, invocations: &Invocations) {
    let waiting_started = position(
        timeline,
        agent_id,
        invocations.waiting,
        "started add_when_released",
    );
    let waiting_finished = position(timeline, agent_id, invocations.waiting, "finished");
    let leaving_started = position(
        timeline,
        agent_id,
        invocations.leaving,
        "started leave_waiter",
    );
    let waking_started = position(
        timeline,
        agent_id,
        invocations.waking,
        "started wake_waiters",
    );
    let leaving = OwnedInvocationId::new(agent_id.agent_id, invocations.leaving).to_string();
    let leaving_waits = timeline
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.invocation_id.as_deref() == Some(leaving.as_str())
                && shown(entry) == "wait clocks::monotonic-clock::wait-for"
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let [leaving_timer, leaving_wait] = leaving_waits[..] else {
        panic!("`leave_waiter` waits on its own timer and on the timer of its background work")
    };
    assert!(waiting_started < leaving_started);
    assert!(leaving_started < leaving_timer);
    assert!(leaving_timer < waking_started);
    assert!(waking_started < leaving_wait);
    assert!(leaving_wait < waiting_finished);
}

/// The control and the invocation starts name the user who asked for them.
fn check_actors(
    timeline: &[TimelineEntry],
    agent_id: &OwnedAgentId,
    invocations: &Invocations,
    account_id: &str,
) -> anyhow::Result<()> {
    let cancel = &timeline[position(
        timeline,
        agent_id,
        invocations.cancelled,
        "control cancel-invocation",
    )];
    let TimelineEvent::Control { actor, .. } = &cancel.event else {
        unreachable!()
    };
    let actor: Value = serde_json::to_value(actor)?;
    assert_eq!(actor["original"]["kind"], "account");
    assert_eq!(actor["original"]["accountId"], account_id);
    let started = &timeline[position(
        timeline,
        agent_id,
        invocations.waiting,
        "started add_when_released",
    )];
    let TimelineEvent::Invocation {
        phase: InvocationPhase::Started,
        caller: Some(caller),
        ..
    } = &started.event
    else {
        panic!("a start has its caller: {started:#?}");
    };
    assert_eq!(
        serde_json::to_value(caller)?["original"]["accountId"],
        account_id
    );
    Ok(())
}
