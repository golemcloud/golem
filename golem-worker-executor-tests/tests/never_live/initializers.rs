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
//! `config` variant of the component is a later revision whose initializer reads a key after
//! the recorded environment read.

use super::{
    Fixture, assert_not_replayable, assert_only_update_entries, assert_stopped_for_good,
    entry_kinds, marked_update, settled_update_outcomes, the_failure, tip,
};
use crate::Tracing;
use golem_common::model::OplogIndex;
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestExecutorOverrides, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, test_dep, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_initializer")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

struct ConfigInitializer(&'static str);

#[test_dep(scope = Shared, label("golem.wasm", "it_agent_initializer_config_release"))]
fn config_initializer_wasm() -> ConfigInitializer {
    ConfigInitializer("it_agent_initializer_config_release")
}

/// A never-live fork whose last update fails stops for good: one `FailedUpdate`, no pending
/// update, and no instance is created after the failure. A fork of the full history diverges at
/// the configuration read that the target's initializer adds. Of two
/// updates queued together, where the first fails, the second runs once in a later generation
/// and succeeds.
#[test]
#[timeout("4m")]
async fn a_failed_update_of_a_never_live_fork_starts_no_further_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_initializer")] agent_initializer: &PrecompiledComponent,
    config_initializer: &ConfigInitializer,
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
        .update_component(&component.id, config_initializer.0)
        .await?
        .revision;
    let plain = executor
        .update_component(&component.id, &agent_initializer.wasm_name)
        .await?
        .revision;
    let (fork, outcomes) = marked_update(&executor, &source, cut, diverging).await?;
    let failed = the_failure(&outcomes)?;
    assert!(
        failed
            .details
            .as_deref()
            .unwrap_or_default()
            .contains("wasi:config/store"),
        "the added configuration read must cause the failure: {failed:?}"
    );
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

/// A never-live fork cut after its `Create` only, updated to a later revision with the same code,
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
    let agent = agent_key!("Initialized", "instantiation".to_string());
    let source = executor.start_agent(&component.id, agent).await?;
    let target = executor
        .update_component(&component.id, "it_agent_initializer_release")
        .await?
        .revision;
    let fork = executor
        .fork_worker_never_live(&source, OplogIndex::from_u64(2))
        .await?;
    let before = tip(&executor, &fork).await?;
    executor.auto_update_worker(&fork, target, false).await?;
    let outcomes = settled_update_outcomes(&executor, &fork, before).await?;
    assert_not_replayable(the_failure(&outcomes)?, None);
    let oplog = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
    assert_only_update_entries(&entry_kinds(&oplog, before));
    assert_stopped_for_good(&executor, &fork, 1).await?;
    Ok(())
}
