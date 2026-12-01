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

//! The core initializer of a never-live fork's target revision (`agent-initializer`): the
//! `key-value` variant of the component is a later revision whose initializer reads a key after
//! the recorded environment read, and the `start-function` variant runs the initializer in the
//! component's start function, at instantiation.

use super::{
    Fixture, assert_only_update_entries, assert_stopped_for_good, assert_successes, entry_kinds,
    marked_update, settled_update_outcomes, the_failure, tip,
};
use crate::Tracing;
use golem_common::model::OplogIndex;
use golem_common::model::oplog::{PublicOplogEntry, UpdateFailureClass};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestExecutorOverrides, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_initializer")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// A never-live fork cut after its `Create` only starts from the initial files with no
/// initialization to replay: the fork cancels the initialization that never started. Its update
/// to a revision whose core initializer reads a key reaches the end of the history on the main
/// cursor, where the never-live owner ends the replay instead of publishing Live: one
/// `SuccessfulUpdate`, no read at the store, no pending update and no further generation. Only a
/// pending snapshot-based update gives the initializer a bootstrap cursor with a live tail, so
/// this fork does not reach that tail; the replay-state unit tests cover it.
///
/// A never-live fork whose last update fails stops for good: one `FailedUpdate`, no pending
/// update, and no instance is created after the failure. A fork of the full history diverges at
/// the key-value read that the target's initializer adds, and the store counts no read. Of two
/// updates queued together, where the first fails, the second runs once in a later generation
/// and succeeds.
#[test]
#[timeout("4m")]
async fn a_failed_update_of_a_never_live_fork_starts_no_further_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_initializer")] agent_initializer: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        storage,
        ..
    } = Fixture::start(
        last_unique_id,
        deps,
        agent_initializer,
        TestExecutorOverrides::default(),
    )
    .await?;
    let agent = agent_key!("Initialized", "e3d".to_string());
    let source = executor
        .start_agent_with(
            &component.id,
            agent.clone(),
            HashMap::from([("PEER_PORT".to_string(), "9".to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    let cut = tip(&executor, &source).await?;
    let diverging = executor
        .update_component(&component.id, "it_agent_initializer_key-value_release")
        .await?
        .revision;
    let plain = executor
        .update_component(&component.id, "it_agent_initializer_release")
        .await?
        .revision;
    // The smallest cut the fork API accepts: the `Create` entry and the pending invocation of
    // the agent's initialization, which never started.
    let create_only = OplogIndex::from_u64(2);
    let reads = storage.calls("get");
    let (create_fork, outcomes) = marked_update(&executor, &source, create_only, diverging).await?;
    assert_successes(&outcomes, 1);
    assert_eq!(storage.calls("get"), reads);
    assert_stopped_for_good(&executor, &create_fork, 1).await?;

    let (fork, outcomes) = marked_update(&executor, &source, cut, diverging).await?;
    the_failure(&outcomes)?;
    assert_eq!(storage.calls("get"), reads);
    assert_stopped_for_good(&executor, &fork, 1).await?;

    let queued = executor.fork_worker_never_live(&source, cut).await?;
    executor
        .auto_update_worker(&queued, diverging, true)
        .await?;
    executor.auto_update_worker(&queued, plain, false).await?;
    let outcomes =
        super::wait_for_update_outcomes(&executor, &queued, OplogIndex::NONE, 2, true).await?;
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(
        matches!(outcomes[0].entry, PublicOplogEntry::FailedUpdate(_)),
        "{outcomes:?}"
    );
    assert!(
        matches!(outcomes[1].entry, PublicOplogEntry::SuccessfulUpdate(_)),
        "{outcomes:?}"
    );
    // One generation for each update: the failed one and the later successful one.
    assert_stopped_for_good(&executor, &queued, 2).await?;
    Ok(())
}

/// A never-live fork cut after its `Create` only, updated to the `start-function` revision,
/// whose core initializer reads the environment in the component's start function: the read
/// reaches the end of the history at instantiation, while the initializer runs on the main
/// cursor. The fork refuses it before the replay settles, so the update has exactly one outcome,
/// a `NotReplayable` `FailedUpdate`, and no `SuccessfulUpdate`. The fork appends only the entries
/// of the update, so the read is not executed, and it stops for good after one generation.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_whose_start_function_reaches_the_end_of_its_history_fails_its_update_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_initializer")] agent_initializer: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        ..
    } = Fixture::start(
        last_unique_id,
        deps,
        agent_initializer,
        TestExecutorOverrides::default(),
    )
    .await?;
    let agent = agent_key!("Initialized", "start-function".to_string());
    let source = executor.start_agent(&component.id, agent).await?;
    let start_function = executor
        .update_component(&component.id, "it_agent_initializer_start-function_release")
        .await?
        .revision;
    let fork = executor
        .fork_worker_never_live(&source, OplogIndex::from_u64(2))
        .await?;
    let before = tip(&executor, &fork).await?;
    executor
        .auto_update_worker(&fork, start_function, false)
        .await?;
    let outcomes = settled_update_outcomes(&executor, &fork, before).await?;
    let failed = the_failure(&outcomes)?;
    assert_eq!(
        failed.failure_class,
        UpdateFailureClass::NotReplayable,
        "{failed:?}"
    );
    let oplog = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
    assert_only_update_entries(&entry_kinds(&oplog, before));
    assert_stopped_for_good(&executor, &fork, 1).await?;
    Ok(())
}
