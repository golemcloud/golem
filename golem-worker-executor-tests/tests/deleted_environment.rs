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

//! The executor runs no agent of a deleted environment. A call to an agent that is not loaded
//! fails before the start, because the component lookup finds no component. An agent that
//! construction publishes after the deletion is retired before it starts. A cursor expiry retires
//! a loaded agent whose delete event the executor missed. Recovery after a restart skips an agent
//! of a deleted environment.

use crate::Tracing;
use anyhow::anyhow;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::registry::v1::CursorExpiredEvent;
use golem_api_grpc::proto::golem::registry::v1::registry_invalidation_event::Payload;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentDto, ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{AgentStatus, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_test_framework::dsl::{TestDsl, within};
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor_test_utils::{
    EmulatedRegistryService, LastUniqueId, PrecompiledComponent, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error,
    start_with_overrides,
};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Semaphore;

inherit_test_dep!(Tracing);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
/// The number of revision lookups of a call to a cold agent before the last lookup of
/// construction. The invocation session reads the metadata of the agent two times, and
/// construction reads it one time.
const LOOKUPS_BEFORE_CONSTRUCTION_HYDRATES: usize = 3;
/// A sleep that is still running when the test deletes the environment. After the restore, the
/// call to the agent comes after the interrupted sleep, which runs again.
const LONG_SLEEP_SECS: u64 = 10;

/// The registry's view of deleted environments: the component metadata lookup finds no component
/// of a deleted environment, as the registry's lookup does.
struct Registry {
    deleted: Mutex<HashSet<EnvironmentId>>,
    held_revision_lookup: HeldLookup,
    /// One permit for each flush of all component metadata (`invalidate_all`).
    flushes: Semaphore,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            deleted: Mutex::default(),
            held_revision_lookup: HeldLookup::default(),
            flushes: Semaphore::new(0),
        }
    }
}

impl Registry {
    fn delete(&self, environment_id: EnvironmentId) {
        self.deleted.lock().unwrap().insert(environment_id);
    }

    fn restore(&self, environment_id: EnvironmentId) {
        self.deleted.lock().unwrap().remove(&environment_id);
    }

    async fn flushed(&self) -> anyhow::Result<()> {
        within(
            LOOKUP_TIMEOUT,
            "a flush of all component metadata",
            self.flushes.acquire(),
        )
        .await??
        .forget();
        Ok(())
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

/// Holds one lookup of a component revision after it has its answer, so the answer reaches its
/// caller only after the test releases it. The lookup to hold is given by the number of revision
/// lookups to let through first.
struct HeldLookup {
    skip: Mutex<Option<usize>>,
    entered: Semaphore,
    release: Semaphore,
}

impl Default for HeldLookup {
    fn default() -> Self {
        Self {
            skip: Mutex::new(None),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

impl HeldLookup {
    fn arm(&self, skip: usize) {
        *self.skip.lock().unwrap() = Some(skip);
    }

    async fn entered(&self) -> anyhow::Result<()> {
        within(
            LOOKUP_TIMEOUT,
            "a held component revision lookup",
            self.entered.acquire(),
        )
        .await??
        .forget();
        Ok(())
    }

    fn release(&self) {
        self.release.add_permits(1);
    }

    async fn hold_if_armed(&self) {
        let hold = {
            let mut skip = self.skip.lock().unwrap();
            match *skip {
                Some(0) => {
                    *skip = None;
                    true
                }
                Some(remaining) => {
                    *skip = Some(remaining - 1);
                    false
                }
                None => false,
            }
        };
        if hold {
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

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
        self.registry.flushes.add_permits(1);
    }
}

struct Fixture {
    executor: TestWorkerExecutor,
    registry: Arc<Registry>,
    /// Sends the registry invalidation events that the event handler of the executor handles.
    registry_service: EmulatedRegistryService,
    component_service: Arc<dyn ComponentService>,
    component: ComponentDto,
}

/// Starts an executor whose component lookups answer through `registry`, and whose registry
/// event handler handles the events of `registry_service`. A registry that one test shares
/// across a restart keeps its deletions.
async fn start_fixture(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    registry: Arc<Registry>,
) -> anyhow::Result<Fixture> {
    let wrapped = Arc::new(Mutex::new(None));
    let registry_service = EmulatedRegistryService::start().await?;
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new({
                let registry = registry.clone();
                let wrapped = wrapped.clone();
                move |inner| {
                    let service: Arc<dyn ComponentService> = Arc::new(RegistryComponentService {
                        inner,
                        registry: registry.clone(),
                    });
                    *wrapped.lock().unwrap() = Some(service.clone());
                    service
                }
            })),
            ..Default::default()
        }
        .with_registry_invalidations(&registry_service),
    )
    .await?;
    let component_service = wrapped
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| anyhow!("the executor did not build its component service"))?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    Ok(Fixture {
        executor,
        registry,
        registry_service,
        component_service,
        component,
    })
}

impl Fixture {
    /// Deletes the environment. The registry hides it, the executor invalidates the component
    /// metadata of the environment, and then the executor unloads its agents. This is the order
    /// of the registry event handler. The handler also invalidates the environment state and the
    /// agent types, which this method does not do.
    async fn delete_environment(&self, environment_id: EnvironmentId) {
        self.registry.delete(environment_id);
        self.component_service
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
        self.executor
            .active_agents()
            .unload_environment(environment_id)
            .await;
    }

    /// The registry sends `CursorExpired` to the event handler of the executor, and this method
    /// waits until the handler has handled it. The registry sends a second `CursorExpired`. The
    /// handler handles events in order, and it starts each `CursorExpired` with a flush of all
    /// component metadata. So at the second flush, the handler has handled the first event.
    async fn expire_the_cursor(&self) -> anyhow::Result<()> {
        self.registry_service
            .send_invalidation(Payload::CursorExpired(CursorExpiredEvent {}));
        self.registry_service
            .send_invalidation(Payload::CursorExpired(CursorExpiredEvent {}));
        self.registry.flushed().await?;
        self.registry.flushed().await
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
    async fn oplog(&self, agent: &OwnedAgentId) -> Vec<OplogEntry> {
        self.executor.stored_oplog(&agent.agent_id).await
    }

    async fn is_cached(&self, agent: &OwnedAgentId) -> bool {
        self.executor
            .active_agents()
            .contains_cached_agent(agent)
            .await
    }
}

fn errors(oplog: &[OplogEntry]) -> usize {
    oplog
        .iter()
        .filter(|entry| matches!(entry, OplogEntry::Error { .. }))
        .count()
}

/// Starts the agent, deletes its environment and makes a call to it, which is refused.
async fn refuse_a_call_after_the_deletion(fixture: &Fixture, name: &str) -> anyhow::Result<()> {
    fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    fixture
        .delete_environment(fixture.component.environment_id)
        .await;
    let refused = fixture
        .healthcheck(name)
        .await
        .err()
        .ok_or_else(|| anyhow!("a call to an agent of a deleted environment must fail"))?;
    assert_worker_error!(
        refused,
        WorkerExecutorError::ComponentNotFound { .. },
        "a call to an agent of a deleted environment fails with ComponentNotFound"
    );
    Ok(())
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
    let fixture = start_fixture(deps, &context, host_api_tests, Arc::default()).await?;
    let name = "deleted-environment-no-start";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    fixture
        .delete_environment(fixture.component.environment_id)
        .await;
    // The unload awaits the first retirement, whose stop removes the agent.
    assert!(!fixture.is_cached(&agent).await);
    let oplog_length = fixture.oplog(&agent).await.len();

    let refused = fixture.healthcheck(name).await;

    // No start: the call fails, the agent is not loaded, and its oplog gets no entry.
    let refused = refused
        .err()
        .ok_or_else(|| anyhow!("a call to an agent of a deleted environment must fail"))?;
    assert_worker_error!(
        refused,
        WorkerExecutorError::ComponentNotFound { .. },
        "a call to an agent of a deleted environment fails with ComponentNotFound"
    );
    assert!(!fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        fixture.oplog(&agent).await.len(),
        oplog_length,
        "a refused start must not write to the agent's oplog"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn a_call_after_the_restore_runs_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = start_fixture(deps, &context, host_api_tests, Arc::default()).await?;
    let name = "deleted-environment-restore";
    refuse_a_call_after_the_deletion(&fixture, name).await?;

    fixture.registry.restore(fixture.component.environment_id);
    let after_restore = fixture.healthcheck(name).await?;

    assert!(
        after_restore,
        "no marker of the deletion outlives the restore"
    );
    Ok(())
}

/// Creates the agent on an executor and stops that executor. The next executor has the agent
/// only in storage, so its first call to the agent builds the agent again.
async fn create_the_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    name: &str,
) -> anyhow::Result<OwnedAgentId> {
    let fixture = start_fixture(deps, context, host_api_tests, Arc::default()).await?;
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    Ok(agent)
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
    let agent = create_the_agent(deps, &context, host_api_tests, name).await?;
    let fixture = Arc::new(start_fixture(deps, &context, host_api_tests, Arc::default()).await?);
    assert!(fixture.healthcheck("deleted-environment-warm-up").await?);
    let errors_before = errors(&fixture.oplog(&agent).await);
    fixture
        .registry
        .held_revision_lookup
        .arm(LOOKUPS_BEFORE_CONSTRUCTION_HYDRATES);
    let call = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.healthcheck(name).await }
    });
    // Construction has the live answer of its last component lookup, and is not published yet.
    fixture.registry.held_revision_lookup.entered().await?;

    fixture
        .delete_environment(fixture.component.environment_id)
        .await;
    fixture.registry.held_revision_lookup.release();
    let refused = call.await?;

    // Construction publishes the agent after the deletion. The agent is retired before its
    // start, and the retirement ends before the call returns.
    assert!(
        !fixture.is_cached(&agent).await,
        "the agent built after the deletion is retired"
    );
    assert!(!fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        errors(&fixture.oplog(&agent).await),
        errors_before,
        "no start runs, so no failed start writes an Error entry"
    );
    let error = refused
        .err()
        .ok_or_else(|| anyhow!("a call to an agent of a deleted environment must fail"))?;
    assert_worker_error!(
        error,
        WorkerExecutorError::Runtime { .. },
        "the start of a retired agent fails with the retirement error"
    );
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
    let fixture = start_fixture(deps, &context, host_api_tests, Arc::default()).await?;
    let name = "deleted-environment-other-environment";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    // The call settles after its caller gets the result, and the status stays `Running` until then.
    fixture
        .executor
        .wait_for_status(&agent, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let oplog_length = fixture.oplog(&agent).await.len();

    fixture.delete_environment(EnvironmentId::new()).await;

    assert!(fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        fixture.oplog(&agent).await.len(),
        oplog_length,
        "the deletion of another environment must not interrupt the agent"
    );
    assert!(fixture.healthcheck(name).await?);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_whose_delete_event_is_missed_is_unloaded_when_the_cursor_expires(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = start_fixture(deps, &context, host_api_tests, Arc::default()).await?;
    let name = "deleted-environment-missed-event";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    // The registry deletes the environment, and the executor gets no delete event.
    fixture.registry.delete(fixture.component.environment_id);
    assert!(fixture.is_cached(&agent).await);

    fixture.expire_the_cursor().await?;

    // The unload awaits the first retirement, whose stop removes the agent.
    assert!(
        !fixture.is_cached(&agent).await,
        "after the cursor expires, an agent of a deleted environment is not loaded"
    );
    assert!(!fixture.executor.worker_is_loaded(&agent).await);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_of_another_environment_keeps_running_when_the_cursor_expires(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let fixture = start_fixture(deps, &context, host_api_tests, Arc::default()).await?;
    let name = "deleted-environment-cursor-other-environment";
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    assert!(fixture.healthcheck(name).await?);
    // The call settles after its caller gets the result, and the status stays `Running` until then.
    fixture
        .executor
        .wait_for_status(&agent, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let oplog_length = fixture.oplog(&agent).await.len();
    fixture.registry.delete(EnvironmentId::new());

    fixture.expire_the_cursor().await?;

    assert!(fixture.executor.worker_is_loaded(&agent).await);
    assert_eq!(
        fixture.oplog(&agent).await.len(),
        oplog_length,
        "the cursor recovery must not interrupt an agent of an environment that is not deleted"
    );
    assert!(fixture.healthcheck(name).await?);
    Ok(())
}

/// An agent that a stopped executor leaves in storage, and the length of its oplog then.
struct StoredAgent {
    agent: OwnedAgentId,
    oplog_length: usize,
}

/// Deletes the environment while a call of the agent runs, then stops the executor. The
/// retirement records the agent as interrupted, so the agent stays in the recovery index.
async fn delete_the_environment_of_a_running_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    registry: Arc<Registry>,
    name: &str,
) -> anyhow::Result<StoredAgent> {
    let fixture = start_fixture(deps, context, host_api_tests, registry).await?;
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    let call = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.component.clone();
        let key = agent_key!("Clock", name);
        async move {
            executor
                .invoke_and_await_agent(&component, &key, "sleep_p3", data_value!(LONG_SLEEP_SECS))
                .await
        }
    });
    fixture
        .executor
        .wait_for_status(&agent, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;
    fixture
        .delete_environment(fixture.component.environment_id)
        .await;
    let interrupted = call.await?;
    assert!(
        interrupted.is_err(),
        "the deletion interrupts the running call"
    );
    let oplog = fixture.oplog(&agent).await;
    assert!(
        matches!(oplog.last(), Some(OplogEntry::Interrupted { .. })),
        "the retirement records the running agent as interrupted, got {:?}",
        oplog.last()
    );
    Ok(StoredAgent {
        agent,
        oplog_length: oplog.len(),
    })
}

#[test]
#[timeout("2 minutes")]
async fn recovery_after_a_restart_skips_an_agent_of_a_deleted_environment(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = Arc::new(Registry::default());
    let interrupted = delete_the_environment_of_a_running_agent(
        deps,
        &context,
        host_api_tests,
        registry.clone(),
        "deleted-environment-recovery",
    )
    .await?;

    // The executor recovers its shard at start, and a failed recovery fails the start.
    let fixture = start_fixture(deps, &context, host_api_tests, registry).await?;

    assert!(!fixture.executor.worker_is_loaded(&interrupted.agent).await);
    assert_eq!(
        fixture.oplog(&interrupted.agent).await.len(),
        interrupted.oplog_length,
        "recovery must not write to the oplog of an agent of a deleted environment"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_skipped_by_recovery_runs_after_the_restore(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = Arc::new(Registry::default());
    let name = "deleted-environment-recovery-restore";
    delete_the_environment_of_a_running_agent(
        deps,
        &context,
        host_api_tests,
        registry.clone(),
        name,
    )
    .await?;
    let fixture = start_fixture(deps, &context, host_api_tests, registry).await?;

    fixture.registry.restore(fixture.component.environment_id);
    let after_restore = fixture.healthcheck(name).await?;

    assert!(
        after_restore,
        "no marker of the deletion outlives the restore"
    );
    Ok(())
}

/// Stops the executor while a call of the agent runs. The environment is not deleted yet, so the
/// agent stays in the recovery index with the status `Running`.
async fn stop_the_executor_of_a_running_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    registry: Arc<Registry>,
    name: &str,
) -> anyhow::Result<StoredAgent> {
    let fixture = start_fixture(deps, context, host_api_tests, registry).await?;
    let agent = fixture
        .executor
        .start_agent(&fixture.component.id, agent_key!("Clock", name))
        .await?;
    let call = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.component.clone();
        let key = agent_key!("Clock", name);
        async move {
            executor
                .invoke_and_await_agent(&component, &key, "sleep_p3", data_value!(LONG_SLEEP_SECS))
                .await
        }
    });
    fixture
        .executor
        .wait_for_status(&agent, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;
    // The call holds a clone of the executor. The test ends the call, so that the drop of the
    // fixture below drops the last clone.
    call.abort();
    let _ = call.await;
    // The executor writes nothing more to the oplog after its invocation loops stop.
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    let oplog_length = fixture.oplog(&agent).await.len();
    drop(fixture);
    Ok(StoredAgent {
        agent,
        oplog_length,
    })
}

/// Starts an executor while the environment of the agent is deleted. Its recovery skips the
/// agent and leaves the agent's oplog as it is. Then the executor stops.
async fn restart_while_the_environment_is_deleted(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    registry: Arc<Registry>,
    stored: &StoredAgent,
) -> anyhow::Result<()> {
    let fixture = start_fixture(deps, context, host_api_tests, registry).await?;
    assert!(!fixture.executor.worker_is_loaded(&stored.agent).await);
    assert_eq!(
        fixture.oplog(&stored.agent).await.len(),
        stored.oplog_length,
        "recovery must not write to the oplog of an agent of a deleted environment"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn an_agent_skipped_by_recovery_resumes_at_the_next_recovery_after_the_restore(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let registry = Arc::new(Registry::default());
    let stored = stop_the_executor_of_a_running_agent(
        deps,
        &context,
        host_api_tests,
        registry.clone(),
        "deleted-environment-recovery-resume",
    )
    .await?;
    let environment_id = context.default_environment_id;
    registry.delete(environment_id);
    restart_while_the_environment_is_deleted(
        deps,
        &context,
        host_api_tests,
        registry.clone(),
        &stored,
    )
    .await?;

    registry.restore(environment_id);
    let fixture = start_fixture(deps, &context, host_api_tests, registry).await?;

    assert!(
        fixture.executor.worker_is_loaded(&stored.agent).await,
        "the recovery after the restore resumes the agent, so its member stayed in the index"
    );
    Ok(())
}
