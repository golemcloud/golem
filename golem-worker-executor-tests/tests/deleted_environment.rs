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

//! The executor runs no agent of a deleted environment: each start reads the deleted state
//! through the component metadata lookup, also the start of an agent built while the deletion
//! arrives.

use crate::Tracing;
use async_trait::async_trait;
use golem_common::model::OwnedAgentId;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentDto, ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

const UNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);

/// The registry's view of deleted environments: the component metadata lookup finds no component
/// of a deleted environment, as the registry's lookup does.
#[derive(Default)]
struct Registry {
    deleted: Mutex<HashSet<EnvironmentId>>,
    held_revision_lookup: HeldLookup,
}

impl Registry {
    fn delete(&self, environment_id: EnvironmentId) {
        self.deleted.lock().unwrap().insert(environment_id);
    }

    fn restore(&self, environment_id: EnvironmentId) {
        self.deleted.lock().unwrap().remove(&environment_id);
    }

    fn answer(&self, metadata: Component) -> Result<Component, WorkerExecutorError> {
        if self
            .deleted
            .lock()
            .unwrap()
            .contains(&metadata.environment_id)
        {
            Err(WorkerExecutorError::ComponentNotFound {
                component_id: metadata.id,
            })
        } else {
            Ok(metadata)
        }
    }
}

/// Holds the next lookup of a component revision after it has its answer, so the answer reaches
/// its caller only after the test releases it.
struct HeldLookup {
    armed: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl Default for HeldLookup {
    fn default() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}

impl HeldLookup {
    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    async fn entered(&self) -> anyhow::Result<()> {
        tokio::time::timeout(LOOKUP_TIMEOUT, self.entered.acquire())
            .await
            .map_err(|_| anyhow::anyhow!("no component revision lookup was held"))??
            .forget();
        Ok(())
    }

    fn release(&self) {
        self.release.add_permits(1);
    }

    async fn hold_if_armed(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
    }
}

struct RegistryComponentService {
    inner: Arc<dyn ComponentService>,
    registry: Arc<Registry>,
}

#[async_trait]
impl ComponentService for RegistryComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        let (component, metadata) = self
            .inner
            .get(engine, component_id, component_revision)
            .await?;
        Ok((component, self.registry.answer(metadata)?))
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        let answer = self
            .inner
            .get_metadata(component_id, forced_revision)
            .await
            .and_then(|metadata| self.registry.answer(metadata));
        if forced_revision.is_some() {
            self.registry.held_revision_lookup.hold_if_armed().await;
        }
        answer
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: EnvironmentId,
        resolving_application: ApplicationId,
        resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_all_metadata_for_environment(&self, environment_id: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }
}

struct Fixture {
    executor: TestWorkerExecutor,
    registry: Arc<Registry>,
    component: ComponentDto,
}

async fn start_fixture(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<Fixture> {
    let registry = Arc::new(Registry::default());
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new({
                let registry = registry.clone();
                move |inner| {
                    Arc::new(RegistryComponentService {
                        inner,
                        registry: registry.clone(),
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    Ok(Fixture {
        executor,
        registry,
        component,
    })
}

impl Fixture {
    /// Deletes the environment of the fixture's component as the registry event does: the
    /// registry hides the environment first, then the executor unloads its agents.
    async fn delete_environment(&self) {
        self.registry.delete(self.component.environment_id);
        self.executor
            .active_agents()
            .unload_environment(self.component.environment_id)
            .await;
    }

    async fn healthcheck(&self, name: &str) -> anyhow::Result<bool> {
        self.executor
            .invoke_and_await_agent(
                &self.component,
                &agent_key!("Clock", name),
                "healthcheck",
                data_value!(),
            )
            .await?
            .into_typed()
    }

    /// Read from the oplog storage, so that the check does not load the agent.
    async fn oplog_length(&self, agent: &OwnedAgentId) -> usize {
        self.executor.stored_oplog(&agent.agent_id).await.len()
    }

    async fn is_cached(&self, agent: &OwnedAgentId) -> bool {
        self.executor
            .active_agents()
            .contains_cached_agent(agent)
            .await
    }

    async fn wait_until_not_cached(&self, agent: &OwnedAgentId) -> anyhow::Result<()> {
        tokio::time::timeout(UNLOAD_TIMEOUT, async {
            while self.is_cached(agent).await {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the agent of the deleted environment stayed cached"))
    }
}

#[test]
#[timeout("2 minutes")]
async fn a_call_does_not_start_an_agent_of_a_deleted_environment(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = start_fixture(deps, &context, host_api_tests).await?;
    let name = "deleted-environment-no-start";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    fixture.delete_environment().await;
    fixture.wait_until_not_cached(&agent).await?;
    let oplog_length = fixture.oplog_length(&agent).await;

    let refused = fixture.healthcheck(name).await;

    // No start: the call fails, the agent is not loaded, and its oplog gets no entry.
    assert!(
        refused.is_err(),
        "a call to an agent of a deleted environment must fail, got {refused:?}"
    );
    assert!(!fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        fixture.oplog_length(&agent).await,
        oplog_length,
        "a refused start must not write to the agent's oplog"
    );

    // No marker outlives a restore: the next call after the restore runs the agent.
    fixture.registry.restore(fixture.component.environment_id);
    assert!(fixture.healthcheck(name).await?);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_built_while_its_environment_is_deleted_does_not_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let name = "deleted-environment-late-construction";
    let agent = {
        let fixture = start_fixture(deps, &context, host_api_tests).await?;
        let agent = fixture
            .executor
            .start_agent(&fixture.component.id, agent_key!("Clock", name))
            .await?;
        assert!(fixture.healthcheck(name).await?);
        agent
    };
    // After a restart the agent is not cached, so the next call builds it again.
    let fixture = Arc::new(start_fixture(deps, &context, host_api_tests).await?);
    assert!(fixture.healthcheck("deleted-environment-warm-up").await?);
    fixture.registry.held_revision_lookup.arm();
    let call = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.healthcheck(name).await }
    });
    // The build has the live answer of its component lookup, but is not published yet.
    fixture.registry.held_revision_lookup.entered().await?;
    fixture.delete_environment().await;
    fixture.registry.held_revision_lookup.release();

    let refused = call.await?;

    assert!(
        refused.is_err(),
        "a call to an agent of a deleted environment must fail, got {refused:?}"
    );
    fixture.wait_until_not_cached(&agent).await?;
    assert!(!fixture.executor.worker_is_loaded(&agent).await);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_of_another_environment_keeps_running_through_the_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = start_fixture(deps, &context, host_api_tests).await?;
    let name = "deleted-environment-other-environment";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    let oplog_length = fixture.oplog_length(&agent).await;

    let other = EnvironmentId::new();
    fixture.registry.delete(other);
    fixture
        .executor
        .active_agents()
        .unload_environment(other)
        .await;

    assert!(fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        fixture.oplog_length(&agent).await,
        oplog_length,
        "the deletion of another environment must not interrupt the agent"
    );
    assert!(fixture.healthcheck(name).await?);
    Ok(())
}
