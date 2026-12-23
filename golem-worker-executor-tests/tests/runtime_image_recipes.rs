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
//! checks that each recreated resource records the same as the replayed one at the same place,
//! and that the getters a guest reads give the same values for both.

use crate::Tracing;
use golem_common::data_value;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::{OplogIndex, OwnedAgentId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{AgentResult, TestDsl, within};
use golem_test_framework::oplog::OplogShape;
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
use wasmtime::component::Resource;
use wasmtime::snapshot::HandleInfo;
use wasmtime_wasi::WasiView;
use wasmtime_wasi::p2::bindings::sockets::tcp::{HostTcpSocket, TcpSocket};
use wasmtime_wasi::p2::bindings::sockets::udp::{HostUdpSocket, UdpSocket};

pub(crate) mod golem;
pub(crate) mod http;
pub(crate) mod storage;
pub(crate) mod streams;
pub(crate) mod wasi;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

type Recipes = Vec<Box<dyn Recipe<TestWorkerCtx>>>;

/// Records every resource of the table of `ctx` that a recipe records. Each resource has one
/// recipe that accepts it; a resource that no recipe accepts is an executor-internal entry the
/// guest does not hold. The capture scope holds every entry, so no record holds another entry
/// inside it; the restart tests of `runtime_images` capture with the guest's real handles. The
/// record of a resource names it by its representation also as handle. The declines of the
/// recipes go to `declines`, which also holds the declines of the recipes of other types.
async fn record_table(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recipes: &Recipes,
    declines: &mut Vec<String>,
) -> Result<Vec<HostResourceRecord>, WorkerExecutorError> {
    let mut reps = WasiView::ctx(ctx)
        .table
        .iter_mut()
        .map(|(rep, _)| rep)
        .collect::<Vec<_>>();
    reps.sort();
    let mut scope = recipes::CaptureScope::new(reps.iter().copied());
    let mut records = Vec::new();
    for rep in reps {
        let mut accepted = Vec::new();
        for recipe in recipes {
            match recipe.record_among(ctx, rep, &mut scope).await {
                Ok(recorded) => {
                    let reserved = recipe.record_bound(ctx, rep, &scope).map_err(|decline| {
                        WorkerExecutorError::runtime(format!(
                            "{} records the resource at {rep} but has no record bound: {decline:?}",
                            recipe.name()
                        ))
                    })?;
                    if recorded.payload.len() as u64 > reserved {
                        return Err(WorkerExecutorError::runtime(format!(
                            "the record bound {reserved} of {} is below its payload of {} bytes",
                            recipe.name(),
                            recorded.payload.len()
                        )));
                    }
                    accepted.push(HostResourceRecord {
                        instance: 0,
                        handle: rep,
                        rep,
                        recipe: recipe.name().to_string(),
                        payload: recorded.payload,
                        depends: recorded.depends,
                        reserved,
                    });
                }
                Err(decline) => declines.push(decline.0),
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
    /// The representation of the recreated resource.
    rep: u32,
    recreated: HostResourceRecord,
}

/// What a guest reads of a resource through getters that leave it as it was, for the types whose
/// native state a record does not hold: the socket options come from the native socket.
async fn native_view(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recipe: &str,
    rep: u32,
) -> Option<Vec<String>> {
    match recipe {
        "wasi:sockets@0.2/tcp-socket" => {
            let socket = || Resource::<TcpSocket>::new_borrow(rep);
            Some(vec![
                format!("{:?}", HostTcpSocket::local_address(ctx, socket())),
                format!("{:?}", HostTcpSocket::remote_address(ctx, socket())),
                format!(
                    "{:?}",
                    HostTcpSocket::keep_alive_enabled(ctx, socket()).await
                ),
                format!(
                    "{:?}",
                    HostTcpSocket::receive_buffer_size(ctx, socket()).await
                ),
            ])
        }
        "wasi:sockets@0.2/udp-socket" => {
            let socket = || Resource::<UdpSocket>::new_borrow(rep);
            Some(vec![
                format!("{:?}", HostUdpSocket::local_address(ctx, socket())),
                format!("{:?}", HostUdpSocket::remote_address(ctx, socket())),
                format!(
                    "{:?}",
                    HostUdpSocket::unicast_hop_limit(ctx, socket()).await
                ),
            ])
        }
        _ => None,
    }
}

/// The native view of a recreated resource and of the replayed one at its place.
struct NativeViews {
    recipe: String,
    rep: u32,
    replayed: Vec<String>,
    recreated: Vec<String>,
}

/// The native views of the recreated resources that have one.
async fn native_views(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recreated: &[Recreated],
) -> Vec<NativeViews> {
    let mut views = Vec::new();
    for resource in recreated {
        let recipe = &resource.record.recipe;
        if let Some(recreated_view) = native_view(ctx, recipe, resource.rep).await {
            let replayed_view = native_view(ctx, recipe, resource.record.rep)
                .await
                .unwrap_or_default();
            views.push(NativeViews {
                recipe: recipe.clone(),
                rep: resource.record.rep,
                replayed: replayed_view,
                recreated: recreated_view,
            });
        }
    }
    views
}

/// Recreates `live` in `ctx` and records each recreated resource.
async fn recreate_and_record(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    recipes: &Recipes,
    live: &[HostResourceRecord],
) -> Result<Vec<Recreated>, WorkerExecutorError> {
    let handles = live
        .iter()
        .map(|record| HandleInfo {
            instance: record.instance,
            index: record.handle,
            table: 0,
            rep: record.rep,
            ty: recipes
                .iter()
                .find(|recipe| recipe.name() == record.recipe)
                .expect("the recipe of a live record exists")
                .resource_type(),
        })
        .collect::<Vec<_>>();
    let made = recipes::recreate(ctx, recipes, live, &handles)
        .await
        .map_err(|miss| WorkerExecutorError::runtime(format!("recreation missed: {miss:?}")))?;
    let captured_of = made
        .iter()
        .map(|((_, handle), rep)| (*rep, *handle))
        .collect::<HashMap<_, _>>();
    let mut scope = recipes::CaptureScope::new(made.values().copied());
    let mut out = Vec::new();
    for record in live {
        let rep = made[&(record.instance, record.handle)];
        let recipe = recipes
            .iter()
            .find(|recipe| recipe.name() == record.recipe)
            .expect("the recipe of a live record exists");
        let recorded = recipe
            .record_among(ctx, rep, &mut scope)
            .await
            .map_err(|decline| {
                WorkerExecutorError::runtime(format!(
                    "the recreated {} declines its record: {decline:?}",
                    record.recipe
                ))
            })?;
        out.push(Recreated {
            record: record.clone(),
            rep,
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
                reserved: record.reserved,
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
    /// The declines of every recipe for every replayed resource.
    replayed_declines: Vec<String>,
    recreated: Vec<Recreated>,
    views: Vec<NativeViews>,
    /// The outcome of recreating each altered set of live records after replay.
    altered: Vec<Result<(), String>>,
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

    /// The native view of the replayed resource of `recipe`, the first in the order of the table.
    fn replayed_view_of(&self, recipe: &str) -> &[String] {
        &self
            .views
            .iter()
            .find(|view| view.recipe == recipe)
            .unwrap_or_else(|| panic!("no {recipe} has a native view"))
            .replayed
    }

    /// Checks that every recreated resource records as the replayed one at its place, and that
    /// its getters give what the replayed one gives.
    fn assert_recreated_as_replayed(&self) {
        for view in &self.views {
            assert_eq!(
                view.recreated, view.replayed,
                "the getters of the recreated {} at {} give what the replayed one gives",
                view.recipe, view.rep
            );
        }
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

/// An agent that keeps resources, and the executor that runs it.
struct Holder {
    executor: Option<TestWorkerExecutor>,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
    /// A method without parameters that changes nothing. Its first call ends with the live
    /// records, and its second call wakes the agent for the replay.
    probe: &'static str,
}

impl Holder {
    /// Starts the `HeldResources` agent `name` of `host-api-tests`.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        Self::start_with(
            deps,
            context,
            component,
            golem_common::agent_key!("HeldResources", name),
            "held",
            TestExecutorOverrides::agent_sockets_enabled(),
        )
        .await
    }

    async fn start_with(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component: &PrecompiledComponent,
        agent: ParsedAgentKey,
        probe: &'static str,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(deps, context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            executor: Some(executor),
            component,
            agent,
            worker_id,
            probe,
        })
    }

    /// Restarts the executor with `overrides`, which later restarts keep.
    async fn restart_with(&mut self, overrides: TestExecutorOverrides) -> anyhow::Result<()> {
        let executor = self.executor.take().expect("executor is running");
        self.executor = Some(executor.restart_with(Teardown::Drop, overrides).await?);
        Ok(())
    }

    async fn probe(&self) -> anyhow::Result<AgentResult> {
        self.executor()
            .invoke_and_await_agent(&self.component, &self.agent, self.probe, data_value!())
            .await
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

    /// Calls the probe and records the resources the agent keeps when it returns; restarts the
    /// executor, replays the agent, and recreates the records after replay.
    async fn observe(self) -> anyhow::Result<Observed> {
        self.observe_altered(|_| Vec::new()).await
    }

    /// Does what `observe` does, and also recreates after replay each set of records that
    /// `alter` makes of the live records.
    async fn observe_altered(
        self,
        alter: fn(&[HostResourceRecord]) -> Vec<Vec<HostResourceRecord>>,
    ) -> anyhow::Result<Observed> {
        self.observe_prepared(alter, |_, _| Box::pin(async { Ok(()) }))
            .await
    }

    /// Does what `observe_altered` does, and runs `prepare` on the restarted executor before
    /// the replay.
    async fn observe_prepared(
        mut self,
        alter: fn(&[HostResourceRecord]) -> Vec<Vec<HostResourceRecord>>,
        prepare: impl for<'a> FnOnce(
            &'a TestWorkerExecutor,
            &'a OwnedAgentId,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<()>>,
    ) -> anyhow::Result<Observed> {
        let (live_tx, live_rx) = tokio::sync::oneshot::channel();
        self.executor()
            .probe_next_agent_invocation_success(&self.worker_id.agent_id, move |ctx| {
                Box::pin(async move {
                    let records = record_table(ctx, &recipes::recipes(), &mut Vec::new()).await?;
                    let _ = live_tx.send(records);
                    Ok(())
                })
            });
        let held = self.probe().await?;
        let live = within(PROBE_TIMEOUT, "the live records", live_rx).await??;

        let executor = self.executor.take().expect("executor is running");
        self.executor = Some(executor.restart(Teardown::Drop).await?);
        prepare(self.executor(), &self.worker_id).await?;
        let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel();
        let captured = live.clone();
        self.executor().probe_next_instance_preparation(
            &self.worker_id.agent_id,
            |_| Box::pin(async { Ok(()) }),
            move |store| {
                Box::pin(async move {
                    let recipes = recipes::recipes();
                    let ctx = store.data_mut().durable_ctx_mut();
                    let mut replayed_declines = Vec::new();
                    let replayed = record_table(ctx, &recipes, &mut replayed_declines).await?;
                    let recreated = recreate_and_record(ctx, &recipes, &captured).await?;
                    let views = native_views(ctx, &recreated).await;
                    let mut altered = Vec::new();
                    for records in alter(&captured) {
                        altered.push(
                            recreate_and_record(ctx, &recipes, &records)
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string()),
                        );
                    }
                    let _ =
                        replayed_tx.send((replayed, replayed_declines, recreated, views, altered));
                    Ok(())
                })
            },
        );
        assert_eq!(
            self.probe().await?,
            held,
            "the replayed agent holds the same resources"
        );
        let (replayed, replayed_declines, recreated, views, altered) =
            within(PROBE_TIMEOUT, "the replayed records", replayed_rx).await??;
        let oplog = self
            .executor()
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        OplogShape::of(&oplog).assert_settled();
        Ok(Observed {
            live,
            replayed,
            replayed_declines,
            recreated,
            views,
            altered,
        })
    }
}
