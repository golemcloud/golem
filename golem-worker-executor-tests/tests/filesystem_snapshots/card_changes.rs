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

//! Snapshot loads of Effect agents whose permission card changes: a manual update to a revision
//! with another card, and a recovery under a card that does not let the agent view itself. The
//! load learns the agent's identity without a permission, and the agent's own code runs under the
//! card of the revision that loads it.

use super::*;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::card::{StoredCard, parse_polymorphic_permission};
use golem_common::model::component::{AgentTypeInitialPermissions, AgentTypeProvisionConfigUpdate};
use golem_worker_executor_test_utils::{Teardown, initial_card};
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::BTreeMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// Both agent types of the fixture restore with an explicit snapshot strategy.
const AGENT_TYPES: [&str; 2] = ["SimpleSqlite", "MultipartSqlite"];

/// Excludes the agent's view of itself, which a read of its own metadata needs.
const NO_SELF_VIEW: &str = "agent(?agent) @ * : view : *";

/// Excludes the read of the variable that holds the name of the agent's type.
const NO_AGENT_TYPE_VARIABLE: &str = "env(?agent) @ * : read : GOLEM_AGENT_TYPE";

/// The state of an agent after one `append` of 17, as `inspect` shows it.
fn one_row() -> serde_json::Value {
    json!({ "count": 1, "values": [[17], [17], [17], [17]] })
}

/// The initial card of `agent_type` in `component`, with each pattern of `excluded` added to the
/// negative grants of its lower bound.
fn card_without(
    component: &ComponentDto,
    agent_type: &str,
    excluded: &[&str],
) -> anyhow::Result<AgentTypeInitialPermissions> {
    let StoredCard::Polymorphic(card) = initial_card(component, agent_type)? else {
        return Err(anyhow!(
            "the initial card of {agent_type} is not polymorphic"
        ));
    };
    let mut lower_negative = card.lower_negative;
    for pattern in excluded {
        lower_negative.push(
            parse_polymorphic_permission(pattern).map_err(|error| anyhow!("{pattern}: {error}"))?,
        );
    }
    Ok(AgentTypeInitialPermissions::from_patterns(
        card.lower_positive,
        lower_negative,
        card.upper_positive,
        card.upper_negative,
    ))
}

/// Adds a revision of `component`, with the same WASM, in which `agent_type` has `card`.
async fn revision_with_card(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_type: &str,
    card: AgentTypeInitialPermissions,
) -> anyhow::Result<ComponentDto> {
    executor
        .update_component_with(
            &component.id,
            component.revision,
            None,
            Some(BTreeMap::from([(
                AgentTypeName(agent_type.to_string()),
                AgentTypeProvisionConfigUpdate {
                    initial_permissions: Some(card),
                    ..Default::default()
                },
            )])),
            vec![],
        )
        .await
}

/// An agent of the fixture with one written row whose snapshot is confirmed.
struct StartedAgent {
    /// The first revision of the component, with the default card.
    first: ComponentDto,
    /// The revision that the agent runs.
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// Stores the fixture with the default card and starts the agent `name` of `agent_type`. With
/// patterns in `excluded`, the agent starts on a second revision whose card excludes them. Then
/// the agent appends 17, and the snapshot of that call is confirmed.
async fn start_with_one_row(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    fixture: &PrecompiledComponent,
    agent_type: &str,
    name: &str,
    excluded: &[&str],
) -> anyhow::Result<StartedAgent> {
    let first = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let component = if excluded.is_empty() {
        first.clone()
    } else {
        let card = card_without(&first, agent_type, excluded)?;
        revision_with_card(executor, &first, agent_type, card).await?
    };
    let agent = agent_key!(agent_type, name);
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "append", data_value!(17.0f64))
        .await?;
    newest_snapshot_confirmed(executor, &worker_id).await?;
    Ok(StartedAgent {
        first,
        component,
        agent,
        worker_id,
    })
}

/// Adds a revision in which the agent's type has `card`, updates the agent to it by hand, and
/// waits for the outcome: `Ok` for a successful update, `Err` with the details of a failed one.
async fn update_by_hand(
    executor: &TestWorkerExecutor,
    started: &StartedAgent,
    agent_type: &str,
    card: AgentTypeInitialPermissions,
) -> anyhow::Result<(ComponentDto, Result<(), String>)> {
    let target = revision_with_card(executor, &started.component, agent_type, card).await?;
    executor
        .manual_update_worker(&started.worker_id, target.revision, false)
        .await?;
    let outcome = poll_some(
        UPDATE_TIMEOUT,
        "the outcome of the manual update",
        || async {
            let metadata = executor.get_worker_metadata(&started.worker_id).await?;
            Ok(metadata.updates.iter().find_map(|record| match record {
                UpdateRecord::SuccessfulUpdate(update)
                    if update.target_revision == target.revision =>
                {
                    Some(Ok(()))
                }
                UpdateRecord::FailedUpdate(update) if update.target_revision == target.revision => {
                    Some(Err(update.details.clone().unwrap_or_default()))
                }
                _ => None,
            }))
        },
    )
    .await?;
    Ok((target, outcome))
}

/// Calls the method `name` without input, and gives its text result.
async fn call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    name: &str,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent(component, agent, name, data_value!())
        .await?
        .into_typed::<String>()
}

/// What `selfId` gives when the card lets the agent view itself.
fn self_id(worker_id: &OwnedAgentId) -> String {
    format!("ok:{}", worker_id.agent_id)
}

#[test]
#[timeout("6m")]
async fn an_effect_agent_updates_to_a_card_that_does_not_let_it_view_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for agent_type in AGENT_TYPES {
        let context = TestContext::new(last_unique_id);
        with_snapshot_store(|store| async move {
            let executor =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let started = start_with_one_row(
                &executor,
                &context,
                snapshot_sqlite_effect,
                agent_type,
                "no-self-view",
                &[],
            )
            .await?;
            let before = call(&executor, &started.component, &started.agent, "selfId").await?;
            let card = card_without(&started.first, agent_type, &[NO_SELF_VIEW])?;

            let (updated, outcome) = update_by_hand(&executor, &started, agent_type, card).await?;

            assert_eq!(outcome, Ok(()), "{agent_type}");
            let state = call(&executor, &updated, &started.agent, "inspect").await?;
            let after = call(&executor, &updated, &started.agent, "selfId").await?;
            let metadata = executor.get_worker_metadata(&started.worker_id).await?;
            assert_eq!(metadata.component_revision, updated.revision);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&state)?,
                one_row()
            );
            assert_eq!(before, self_id(&started.worker_id));
            // The load did not give the agent the view of itself that the new card excludes.
            assert_eq!(after, "denied");
            executor.release().await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("6m")]
async fn an_effect_agent_updates_to_a_card_that_does_not_let_it_read_its_type_variable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for agent_type in AGENT_TYPES {
        let context = TestContext::new(last_unique_id);
        with_snapshot_store(|store| async move {
            let executor =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let started = start_with_one_row(
                &executor,
                &context,
                snapshot_sqlite_effect,
                agent_type,
                "no-type-variable",
                &[],
            )
            .await?;
            let card = card_without(&started.first, agent_type, &[NO_AGENT_TYPE_VARIABLE])?;

            let (updated, outcome) = update_by_hand(&executor, &started, agent_type, card).await?;

            assert_eq!(outcome, Ok(()), "{agent_type}");
            let state = call(&executor, &updated, &started.agent, "inspect").await?;
            let metadata = executor.get_worker_metadata(&started.worker_id).await?;
            assert_eq!(metadata.component_revision, updated.revision);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&state)?,
                one_row()
            );
            executor.release().await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn an_effect_agent_without_identity_permissions_updates_to_a_card_with_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent_type = "SimpleSqlite";
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let started = start_with_one_row(
            &executor,
            &context,
            snapshot_sqlite_effect,
            agent_type,
            "no-identity-permissions",
            &[NO_SELF_VIEW, NO_AGENT_TYPE_VARIABLE],
        )
        .await?;
        let before = call(&executor, &started.component, &started.agent, "selfId").await?;
        let card = card_without(&started.first, agent_type, &[])?;

        let (updated, outcome) = update_by_hand(&executor, &started, agent_type, card).await?;

        assert_eq!(outcome, Ok(()));
        let state = call(&executor, &updated, &started.agent, "inspect").await?;
        let after = call(&executor, &updated, &started.agent, "selfId").await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state)?,
            one_row()
        );
        assert_eq!(before, "denied");
        assert_eq!(after, self_id(&started.worker_id));
        executor.release().await?;
        Ok(())
    })
    .await
}

#[test]
#[timeout("6m")]
async fn the_restore_code_of_an_effect_agent_runs_under_the_card_of_the_new_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent_type = "SimpleSqlite";
    // The restore of a "probe-" agent reads the agent's own ID and keeps what it saw. The first
    // case: only the new card lets the agent view itself. The second: only the old card does.
    let cases: [(&str, &[&str], &[&str]); 2] = [
        ("probe-new-card-allows", &[NO_SELF_VIEW], &[]),
        ("probe-new-card-denies", &[], &[NO_SELF_VIEW]),
    ];
    for (name, old_card_excludes, new_card_excludes) in cases {
        let context = TestContext::new(last_unique_id);
        with_snapshot_store(|store| async move {
            let executor =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let started = start_with_one_row(
                &executor,
                &context,
                snapshot_sqlite_effect,
                agent_type,
                name,
                old_card_excludes,
            )
            .await?;
            let card = card_without(&started.first, agent_type, new_card_excludes)?;

            let (updated, outcome) = update_by_hand(&executor, &started, agent_type, card).await?;

            assert_eq!(outcome, Ok(()), "{name}");
            let saw = call(&executor, &updated, &started.agent, "restoreSaw").await?;
            let expected = if new_card_excludes.is_empty() {
                self_id(&started.worker_id)
            } else {
                "denied".to_string()
            };
            assert_eq!(saw, expected, "{name}");
            executor.release().await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn an_effect_agent_that_cannot_view_itself_recovers_from_its_snapshot_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let started = start_with_one_row(
            &executor,
            &context,
            snapshot_sqlite_effect,
            "SimpleSqlite",
            "recovery-without-self-view",
            &[NO_SELF_VIEW],
        )
        .await?;

        let executor = executor.restart(Teardown::Drop).await?;
        let mut events = executor.capture_output(&started.worker_id).await?;
        let state = call(&executor, &started.component, &started.agent, "inspect").await?;

        assert_snapshot_recovery_loaded(&mut events).await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state)?,
            one_row()
        );
        executor.release().await?;
        Ok(())
    })
    .await
}
