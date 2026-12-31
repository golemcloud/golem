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
use crate::custom_durability_support::{GENERATOR, custom_starts, sends_owned_by};
use axum::{Router, extract::Query, routing::any};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentStatus, IdempotencyKey};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, WorkerExecutorTestDependencies,
    start,
};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::{Semaphore, mpsc};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("permissions_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("custom_durability_effect")]
    PrecompiledComponent
);

const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);

async fn serial_agent_idles_at_guest_queue(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    fixture: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<()> {
    let executor = start(deps, context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let declaration = component
        .metadata
        .agent_types
        .iter()
        .find(|agent| agent.declaration.type_name.0 == agent_type)
        .expect("idle probe declaration");
    assert!(
        declaration.declaration.serial,
        "the next call must cross the serial admission gate"
    );
    let key = agent_key!(agent_type, "guest-queue");
    let agent = executor.start_agent(&component.id, key.clone()).await?;

    let starting_identity: String = within(
        WAIT,
        "park to return while its background task waits on guest-only state",
        executor.invoke_and_await_typed(&component, &key, "park", data_value!()),
    )
    .await??;
    executor
        .wait_for_status(&agent, AgentStatus::Idle, WAIT)
        .await?;
    let completed: bool = within(
        WAIT,
        "a serial sibling to start before the queue is released",
        executor.invoke_and_await_typed(&component, &key, "completed", data_value!()),
    )
    .await??;
    assert!(
        !completed,
        "the background task must still wait for the queue"
    );

    let releasing_identity: String = within(
        WAIT,
        "a serial sibling to release the guest queue",
        executor.invoke_and_await_typed(&component, &key, "release", data_value!()),
    )
    .await??;
    assert_ne!(
        starting_identity, releasing_identity,
        "the release must run in a different invocation"
    );
    poll_until(
        WAIT,
        POLL,
        "the parked task to finish exactly once",
        || async {
            let completed: bool = executor
                .invoke_and_await_typed(&component, &key, "completed", data_value!())
                .await?;
            Ok(if completed {
                Ok(())
            } else {
                Err("the queue receiver did not finish".to_string())
            })
        },
    )
    .await?;
    let observations: Vec<String> = executor
        .invoke_and_await_typed(&component, &key, "observations", data_value!())
        .await?;
    assert_eq!(
        observations,
        vec![starting_identity.clone(), starting_identity],
        "spawned work must keep its starting invocation after the result and a sibling wake"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn ts_serial_agent_idles_at_guest_queue(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_agent_idles_at_guest_queue(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "TsIdleProbe",
    )
    .await
}

#[test]
#[timeout("2m")]
async fn effect_serial_agent_idles_at_guest_queue(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("permissions_effect")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_agent_idles_at_guest_queue(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "EffectIdleProbe",
    )
    .await
}

#[test]
#[timeout("2m")]
async fn scala_serial_agent_idles_at_guest_queue(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_agent_idles_at_guest_queue(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "ScalaIdleProbe",
    )
    .await
}

async fn overlapping_scopes_replay_without_repeating_effects(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    fixture: &PrecompiledComponent,
    agent_type: &str,
    method: &str,
    input: fn(u16) -> TypedSchemaValue,
) -> anyhow::Result<()> {
    let gates = Arc::new([Semaphore::new(0), Semaphore::new(0)]);
    let arrivals = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let (entered, mut requests) = mpsc::unbounded_channel();
    let server = LocalHttpServer::serve(Router::new().route(
        "/callback",
        any({
            let gates = gates.clone();
            let arrivals = arrivals.clone();
            let effects = effects.clone();
            move |Query(params): Query<HashMap<String, String>>| {
                let gates = gates.clone();
                let arrivals = arrivals.clone();
                let effects = effects.clone();
                let entered = entered.clone();
                async move {
                    let payload = &params["payload"];
                    if payload == "nested" {
                        let index = arrivals.fetch_add(1, Ordering::SeqCst);
                        if index < 2 {
                            entered.send(index).unwrap();
                            gates[index].acquire().await.unwrap().forget();
                        }
                    }
                    format!("{}-{payload}", effects.fetch_add(1, Ordering::SeqCst))
                }
            }
        }),
    ))
    .await?;
    let executor = start(deps, context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let declaration = component
        .metadata
        .agent_types
        .iter()
        .find(|agent| agent.declaration.type_name.0 == agent_type)
        .expect("durability probe declaration");
    assert!(
        !declaration.declaration.serial,
        "an unmarked agent must admit overlapping invocations"
    );
    let key = agent_key!(agent_type, "overlapping-scopes");
    let worker = executor
        .start_agent_with(&component.id, key.clone(), server.env(), Vec::new())
        .await?;
    let a_key = IdempotencyKey::fresh();
    let b_key = IdempotencyKey::fresh();
    let call_input = input(server.port());

    let a = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let key = key.clone();
        let request = a_key.clone();
        let input = call_input.clone();
        let method = method.to_string();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &key, &request, &method, input)
                .await
        }
    });
    assert_eq!(
        within(WAIT, "A to enter its nested durable body", requests.recv()).await?,
        Some(0)
    );
    let b = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let key = key.clone();
        let request = b_key.clone();
        let input = call_input.clone();
        let method = method.to_string();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &key, &request, &method, input)
                .await
        }
    });
    assert_eq!(
        within(
            WAIT,
            "B to enter while A's durable body is blocked",
            requests.recv()
        )
        .await?,
        Some(1)
    );
    gates[1].add_permits(1);
    let b_result = within(WAIT, "B to finish before A", b)
        .await???
        .into_typed::<Vec<String>>()?;
    assert_eq!(b_result, ["0-nested", "1-root-sibling"]);
    gates[0].add_permits(1);
    let a_result = within(WAIT, "A to finish after B", a)
        .await???
        .into_typed::<Vec<String>>()?;
    assert_eq!(a_result, ["2-nested", "3-root-sibling"]);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, WAIT)
        .await?;

    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let anchors = history.method_starts(method);
    assert_eq!(anchors.len(), 2);
    for anchor in anchors {
        let roots = custom_starts(&history, GENERATOR, anchor.oplog_index);
        assert_eq!(roots.len(), 1, "each invocation has one root sibling");
        assert_eq!(roots[0].parent, None);
        assert_eq!(sends_owned_by(&history, roots[0].index).len(), 1);
        let parents = custom_starts(
            &history,
            "golem-it::test-generator-parent",
            anchor.oplog_index,
        );
        assert_eq!(parents.len(), 1);
        assert_eq!(
            parents[0].parent, None,
            "a sibling invocation must not inherit the open scope"
        );
        let nested = custom_starts(&history, GENERATOR, parents[0].index);
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].parent, Some(parents[0].index));
        assert_eq!(sends_owned_by(&history, nested[0].index).len(), 1);
    }
    OplogShape::of(&history).assert_settled();

    let executor = executor.restart(Teardown::Drop).await?;
    for (request, expected) in [(&a_key, &a_result), (&b_key, &b_result)] {
        let replayed = executor
            .invoke_and_await_agent_with_key(&component, &key, request, method, call_input.clone())
            .await?
            .into_typed::<Vec<String>>()?;
        assert_eq!(&replayed, expected);
    }
    let fresh = executor
        .invoke_and_await_agent(&component, &key, method, call_input)
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(fresh, ["4-nested", "5-root-sibling"]);
    assert_eq!(
        effects.load(Ordering::SeqCst),
        6,
        "completed replay must not call the provider again"
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, WAIT)
        .await?;
    OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

#[test]
#[timeout("4m")]
async fn ts_overlapping_durability_scopes_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    overlapping_scopes_replay_without_repeating_effects(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "CustomDurabilityTs",
        "nested",
        |port| data_value!(f64::from(port)),
    )
    .await
}

#[test]
#[timeout("4m")]
async fn effect_overlapping_durability_scopes_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("custom_durability_effect")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    overlapping_scopes_replay_without_repeating_effects(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "EffectCustomDurability",
        "nestedNoInput",
        |port| data_value!(f64::from(port)),
    )
    .await
}

#[test]
#[timeout("4m")]
async fn scala_overlapping_durability_scopes_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    overlapping_scopes_replay_without_repeating_effects(
        deps,
        &TestContext::new(last_unique_id),
        fixture,
        "ScalaCustomDurability",
        "nestedNoInput",
        |_| data_value!(),
    )
    .await
}
