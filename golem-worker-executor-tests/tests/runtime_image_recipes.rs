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

//! The recipes of the host resources, checked against replay. An agent makes resources as agents
//! do and keeps them in its state. When its last method returns, the test records each resource
//! it holds. The executor then restarts over the same storage and replays the agent, which gives
//! the state that replay reconstruction makes. The test recreates the records in that context and
//! checks that each recreated resource records the same as the replayed one at the same place.

use crate::Tracing;
use golem_common::data_value;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{TestDsl, within};
use golem_worker_executor::durable_host::DurableWorkerCtx;
use golem_worker_executor::durable_host::DurableWorkerCtxView;
use golem_worker_executor::durable_host::runtime_image::codec::HostResourceRecord;
use golem_worker_executor::durable_host::runtime_image::recipes::{self, Recipe};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerCtx, TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::time::Duration;
use test_r::inherit_test_dep;
use wasmtime_wasi::WasiView;

pub(crate) mod wasi;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

type Recipes = Vec<Box<dyn Recipe<TestWorkerCtx>>>;

/// Records every resource of the table of `ctx` that a recipe records. Each resource has one
/// recipe that accepts it; a resource that no recipe accepts is an executor-internal entry the
/// guest does not hold. The record of a resource names it by its representation also as handle.
async fn record_table(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recipes: &Recipes,
) -> Result<Vec<HostResourceRecord>, WorkerExecutorError> {
    let mut reps = WasiView::ctx(ctx)
        .table
        .iter_mut()
        .map(|(rep, _)| rep)
        .collect::<Vec<_>>();
    reps.sort();
    let mut records = Vec::new();
    for rep in reps {
        let mut accepted = Vec::new();
        for recipe in recipes {
            if let Ok(recorded) = recipe.record(ctx, rep).await {
                accepted.push(HostResourceRecord {
                    instance: 0,
                    handle: rep,
                    rep,
                    recipe: recipe.name().to_string(),
                    payload: recorded.payload,
                    depends: recorded.depends,
                });
            }
        }
        if accepted.len() > 1 {
            return Err(WorkerExecutorError::runtime(format!(
                "the resource {rep} is accepted by several recipes: {:?}",
                accepted
                    .iter()
                    .map(|record| &record.recipe)
                    .collect::<Vec<_>>()
            )));
        }
        records.extend(accepted);
    }
    Ok(records)
}

/// What a recipe records of a recreated resource, with its dependencies named by their
/// representations at capture, so that it compares with a record of the replayed resource.
struct Recreated {
    record: HostResourceRecord,
    recreated: HostResourceRecord,
}

/// Recreates `live` in `ctx` and records each recreated resource.
async fn recreate_and_record(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recipes: &Recipes,
    live: &[HostResourceRecord],
) -> Result<Vec<Recreated>, WorkerExecutorError> {
    let made = recipes::recreate(ctx, recipes, live)
        .await
        .map_err(|miss| WorkerExecutorError::runtime(format!("recreation missed: {miss:?}")))?;
    let captured_of = made
        .iter()
        .map(|((_, handle), rep)| (*rep, *handle))
        .collect::<HashMap<_, _>>();
    let mut out = Vec::new();
    for record in live {
        let rep = made[&(record.instance, record.handle)];
        let recipe = recipes
            .iter()
            .find(|recipe| recipe.name() == record.recipe)
            .expect("the recipe of a live record exists");
        let recorded = recipe.record(ctx, rep).await.map_err(|decline| {
            WorkerExecutorError::runtime(format!(
                "the recreated {} declines its record: {decline:?}",
                record.recipe
            ))
        })?;
        out.push(Recreated {
            record: record.clone(),
            recreated: HostResourceRecord {
                instance: record.instance,
                handle: record.handle,
                rep: record.rep,
                recipe: record.recipe.clone(),
                payload: recorded.payload,
                depends: recorded
                    .depends
                    .iter()
                    .map(|rep| captured_of.get(rep).copied().unwrap_or(u32::MAX))
                    .collect(),
            },
        });
    }
    Ok(out)
}

/// The records of one agent: at the end of its last method, after replay, and of the resources
/// recreated from the first after replay.
struct Observed {
    live: Vec<HostResourceRecord>,
    replayed: Vec<HostResourceRecord>,
    recreated: Vec<Recreated>,
}

impl Observed {
    /// The live record of the resources of `recipe`, in the order of the table.
    fn live_of(&self, recipe: &str) -> Vec<&HostResourceRecord> {
        self.live
            .iter()
            .filter(|record| record.recipe == recipe)
            .collect()
    }

    fn replayed_at(&self, rep: u32) -> Option<&HostResourceRecord> {
        self.replayed.iter().find(|record| record.rep == rep)
    }

    /// Checks that every recreated resource records as the replayed one at its place.
    fn assert_recreated_as_replayed(&self) {
        for recreated in &self.recreated {
            let replayed = self.replayed_at(recreated.record.rep).unwrap_or_else(|| {
                panic!(
                    "replay holds no {} at {}",
                    recreated.record.recipe, recreated.record.rep
                )
            });
            assert_eq!(
                replayed.recipe, recreated.record.recipe,
                "replay holds the same type at {}",
                recreated.record.rep
            );
            assert_eq!(
                (&recreated.recreated.payload, &recreated.recreated.depends),
                (&replayed.payload, &replayed.depends),
                "the recreated {} at {} records as the replayed one",
                recreated.record.recipe,
                recreated.record.rep
            );
        }
    }
}

/// An agent of the `HeldResources` type of `host-api-tests` and the executor that runs it.
struct Holder {
    executor: Option<TestWorkerExecutor>,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl Holder {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(
            deps,
            context,
            TestExecutorOverrides::agent_sockets_enabled(),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let agent = golem_common::agent_key!("HeldResources", name);
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            executor: Some(executor),
            component,
            agent,
            worker_id,
        })
    }

    fn executor(&self) -> &TestWorkerExecutor {
        self.executor.as_ref().expect("executor is running")
    }

    async fn call<T: FromSchema>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor()
            .invoke_and_await_agent(&self.component, &self.agent, method, params)
            .await?
            .into_typed::<T>()
    }

    /// Calls `held` and records the resources the agent keeps when it returns; restarts the
    /// executor, replays the agent, and recreates the records after replay.
    async fn observe(mut self) -> anyhow::Result<Observed> {
        let (live_tx, live_rx) = tokio::sync::oneshot::channel();
        self.executor()
            .probe_next_agent_invocation_success(&self.worker_id.agent_id, move |ctx| {
                Box::pin(async move {
                    let records = record_table(ctx, &recipes::recipes()).await?;
                    let _ = live_tx.send(records);
                    Ok(())
                })
            });
        let held = self.call::<u32>("held", data_value!()).await?;
        let live = within(PROBE_TIMEOUT, "the live records", live_rx).await??;

        let executor = self.executor.take().expect("executor is running");
        self.executor = Some(executor.restart(Teardown::Drop).await?);
        let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel();
        let captured = live.clone();
        self.executor().probe_next_instance_preparation(
            &self.worker_id.agent_id,
            |_| Box::pin(async { Ok(()) }),
            move |store| {
                Box::pin(async move {
                    let recipes = recipes::recipes();
                    let ctx = store.data_mut().durable_ctx_mut();
                    let replayed = record_table(ctx, &recipes).await?;
                    let recreated = recreate_and_record(ctx, &recipes, &captured).await?;
                    let _ = replayed_tx.send((replayed, recreated));
                    Ok(())
                })
            },
        );
        assert_eq!(
            self.call::<u32>("held", data_value!()).await?,
            held,
            "the replayed agent holds the same resources"
        );
        let (replayed, recreated) =
            within(PROBE_TIMEOUT, "the replayed records", replayed_rx).await??;
        self.executor()
            .check_oplog_is_queryable(&self.worker_id)
            .await?;
        Ok(Observed {
            live,
            replayed,
            recreated,
        })
    }
}
