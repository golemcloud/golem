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

//! Runtime images of invocations in flight for the SDKs other than the Rust SDK. The agent of each
//! SDK has two workers in one invocation. Each waits for its own timers and keeps a sum in a local
//! variable, so the stack, the heap and the scheduler of the language runtime must all come back.

use super::{
    InFlightFixture, first_recovery, frequent_images, is_timer, open_entries, position_of,
    recoveries_until_end_of, start_component_fixture, starts_no_call,
};
use crate::Tracing;
use golem_common::data_value;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

async fn start_walker(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    component: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<InFlightFixture> {
    start_component_fixture(
        deps,
        last_unique_id,
        component,
        agent_type,
        frequent_images,
        None,
        |component, _| Ok(component),
    )
    .await
}

/// Checks the result of `walk`: each worker made its steps in order, with the running sum of their
/// numbers. How the steps of the two workers interleave depends on when the crash was.
fn assert_steps(result: &str, tag: &str) {
    let (slow, quick): (Vec<_>, Vec<_>) = result
        .split(' ')
        .partition(|step| step.starts_with(&format!("{tag}-slow")));
    assert_eq!(
        slow,
        ["1:1", "2:3", "3:6"].map(|step| format!("{tag}-slow-{step}")),
        "the steps of the slow worker"
    );
    assert_eq!(
        quick,
        ["1:1", "2:3", "3:6", "4:10"].map(|step| format!("{tag}-quick-{step}")),
        "the steps of the quick worker"
    );
}

/// Whether the image at `position` holds `walks` running invocations, each with two ended timers and
/// one that it waits for.
fn holds_walks(oplog: &[PublicOplogEntryWithIndex], position: usize, walks: usize) -> bool {
    let Some(open) = open_entries(&oplog[position]) else {
        return false;
    };
    let before = &oplog[..position];
    let ended = before
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => Some(end.start_index),
            _ => None,
        })
        .collect::<HashSet<_>>();
    open.invocations.len() == walks
        && open.invocations.iter().all(|invocation| {
            let timers = before
                .iter()
                .filter(|entry| {
                    is_timer(entry)
                        && matches!(&entry.entry, PublicOplogEntry::Start(start)
                            if start.invocation_id.is_some_and(|id| id.anchor == *invocation))
                })
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            matches!(
                oplog[position_of(oplog, *invocation)].entry,
                PublicOplogEntry::AgentInvocationStarted(_)
            ) && timers.iter().filter(|timer| ended.contains(timer)).count() >= 2
                && timers.iter().any(|timer| open.calls.contains(timer))
        })
}

/// Starts one `walk` for each of `tags` and crashes the agent at an image that holds them all, after
/// two timers of each. Checks that the start restored such an image and kept it, that the walks give
/// the right results, and that a full replay gives the same ones.
async fn assert_walks_continue_from_an_image(
    fixture: InFlightFixture,
    tags: &[&str],
) -> anyhow::Result<()> {
    let walks = tags
        .iter()
        .map(|tag| fixture.spawn("walk", data_value!(*tag)))
        .collect::<Vec<_>>();
    let image = fixture
        .latest_image_with(
            "an image of every walk after two timers of each",
            |oplog, position| holds_walks(oplog, position, tags.len()),
            starts_no_call,
        )
        .await?;

    let mut events = fixture.executor.capture_output(&fixture.worker_id).await?;
    fixture.executor.simulated_crash(&fixture.worker_id).await?;
    let mut results = Vec::new();
    for (walk, tag) in walks.into_iter().zip(tags) {
        let result = walk.await??.into_typed::<String>()?;
        assert_steps(&result, tag);
        results.push(result);
    }
    let finished = fixture.finished().await?;
    let mut finished_in_order_of_tags = finished.clone();
    finished_in_order_of_tags.sort();
    results.sort();
    assert_eq!(
        finished_in_order_of_tags, results,
        "each walk finished once"
    );

    // The agent can have written a later image before the crash, so the restored one is checked.
    let restored = first_recovery(&mut events).await?;
    assert!(restored >= image, "the start used an older image");
    let oplog = fixture.oplog().await?;
    assert!(
        holds_walks(&oplog, position_of(&oplog, restored), tags.len()),
        "the start restored the image at {restored}, which does not hold every walk"
    );
    let later = recoveries_until_end_of(&mut events, "finished").await?;
    assert!(later.is_empty(), "the agent kept the image: {later:?}");
    fixture.assert_full_replay_gives(&finished).await?;
    Ok(())
}

/// The runtime of the guest is QuickJS, and the two workers are promises.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_typescript_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_walker(deps, last_unique_id, component, "InFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["only"]).await
}

/// The two workers are fibers of the Effect runtime.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_effect_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_walker(deps, last_unique_id, component, "InFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["only"]).await
}

/// The two workers are futures.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_scala_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_walker(deps, last_unique_id, component, "InFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["only"]).await
}

/// The two workers are goroutines, which the scheduler of the guest runs.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_go_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_go")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_walker(deps, last_unique_id, component, "InFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["only"]).await
}

/// The two workers are tasks of one task group.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_moonbit_invocation_continues_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_walker(deps, last_unique_id, component, "InFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["only"]).await
}

/// Two invocations at once share one event loop, so the image holds the timers and the promises of
/// both.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn overlapping_typescript_invocations_continue_from_an_image_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        start_walker(deps, last_unique_id, component, "OverlappingInFlightWalker").await?;
    assert_walks_continue_from_an_image(fixture, &["first", "second"]).await
}
