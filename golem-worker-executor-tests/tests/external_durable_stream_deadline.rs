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

use super::{Server, StreamFixture, bearer_secret};
use crate::Tracing;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevisionSelector,
    CanonicalAgentSecretPath,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::external_durable_stream::DurableStreamErrorKind;
use golem_common::model::oplog::{HostRequest, OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::{AgentStatus, OwnedAgentId};
use golem_common::schema::FromSchema;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::AgentDeploymentDetails;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::services::active_agents::memory_probe::{MemoryProbe, MemorySnapshot};
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, SharedResourceLimits, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);

#[test]
#[timeout("120s")]
async fn recorded_auth_refusal_survives_start_admission_past_deadline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "refused-selection-token",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
    } = StreamFixture::with_executor(
        server,
        &context,
        executor,
        fixture,
        agent_key!("AuthenticatedDurableStreams", "refused-selection-deadline"),
    )
    .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(server.url.clone()),
        )
        .await?;
    secret.revision = secret.revision.next()?;
    secret.destinations = vec!["https://unrelated.example".parse()?];
    secrets.set_agent_secret(secret);
    let mut admission = executor
        .gate_after_next_append(&id.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemAgentDurableStreamReaderRead,
                    ..
                }
            )
        })
        .await;
    let read =
        executor.invoke_and_await_agent(&component, &agent, "read_open_reader", data_value!());
    let delay_admission = async {
        within(
            GATE_TIMEOUT,
            "refused read Start is recorded",
            admission.entered(),
        )
        .await?;
        let OplogEntry::Start {
            request: Some(OplogPayload::SerializedInline { bytes, .. }),
            ..
        } = admission.entry()
        else {
            panic!("the read Start has an inline request");
        };
        let HostRequest::DurableStreamRead(request) =
            golem_common::serialization::decode::<HostRequest>(&bytes)
                .map_err(anyhow::Error::msg)?
        else {
            panic!("the gate holds the read Start");
        };
        let refusal = request.auth.unwrap().revision.unwrap_err();
        assert_eq!(refusal.kind, DurableStreamErrorKind::PermissionDenied);
        assert!(refusal.message.contains("golem-egress-auth: destination:"));
        assert!(request.substitutions.is_empty());
        // The gate establishes that selection has completed. This wait only expires the
        // retained reader's 30-second attempt budget while its Start admission is held.
        tokio::time::sleep(Duration::from_millis(request.options.timeout_ms + 100)).await;
        admission.release();
        anyhow::Ok(refusal)
    };
    let (result, refusal) = tokio::join!(read, delay_admission);
    let refusal = refusal?;
    assert_eq!(
        result?.into_typed::<Result<Vec<String>, String>>()?,
        Err(format!(
            "DurableStreamErrorKind::PermissionDenied: {}",
            refusal.message
        )),
        "a completed selection refusal must not become a retryable timeout"
    );
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    let owner_reads = secrets.environment_owner_calls();
    let revision_reads = secrets.agent_secret_revision_calls();
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
        .await?;
    assert_eq!(secrets.environment_owner_calls(), owner_reads);
    assert_eq!(secrets.agent_secret_revision_calls(), revision_reads);
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

/// How long [`SlowOwner`] holds an owner lookup once it is armed: longer than the 30-second
/// timeout of `ReadOptions::default()`.
const SLOW_OWNER_LOOKUP: Duration = Duration::from_secs(32);

/// An [`EnvironmentStateService`] whose owner lookups are delayed after the
/// test arms it. Started/completed counts distinguish cancelling a lookup at the deadline
/// from waiting for it and only then noticing that the deadline passed.
struct SlowOwner {
    inner: TestEnvironmentStateService,
    armed: AtomicBool,
    started: AtomicUsize,
    completed: AtomicUsize,
    delay: Duration,
}

#[async_trait::async_trait]
impl EnvironmentStateService for SlowOwner {
    async fn get_environment_owner(
        &self,
        id: EnvironmentId,
    ) -> Result<Option<EnvironmentOwnerPattern>, WorkerExecutorError> {
        if self.armed.load(Ordering::SeqCst) {
            self.started.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.completed.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get_environment_owner(id).await
    }

    async fn get_agent_deployment(
        &self,
        id: EnvironmentId,
        name: &AgentTypeName,
    ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
        self.inner.get_agent_deployment(id, name).await
    }

    async fn get_agent_secrets(
        &self,
        id: EnvironmentId,
    ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
        self.inner.get_agent_secrets(id).await
    }

    async fn get_agent_secret_revision(
        &self,
        environment: EnvironmentId,
        owner: AgentSecretOwner,
        id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        selector: AgentSecretRevisionSelector,
        mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        self.inner
            .get_agent_secret_revision(environment, owner, id, path, selector, mode)
            .await
    }

    async fn get_retry_policies(
        &self,
        id: EnvironmentId,
    ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
        self.inner.get_retry_policies(id).await
    }
}

#[test]
#[timeout("120s")]
async fn whole_attempt_deadline_includes_current_owner_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(SlowOwner {
        inner: TestEnvironmentStateService::default(),
        armed: AtomicBool::new(false),
        started: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        delay: SLOW_OWNER_LOOKUP,
    });
    secrets.inner.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "test-ds-secret",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::with_executor(
        server,
        &context,
        executor,
        fixture,
        agent_key!("AuthenticatedDurableStreams", "slow-owner"),
    )
    .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(server.url.clone()),
        )
        .await?;
    secrets.armed.store(true, Ordering::SeqCst);
    // The raw reader makes one attempt without SDK retries. Current selection must use
    // the same deadline as the physical send, so even the first lookup cannot finish.
    let result = executor
        .invoke_and_await_agent(&component, &agent, "read_open_reader", data_value!())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert!(result.unwrap_err().contains("Timeout"));
    assert!(
        secrets.started.load(Ordering::SeqCst) > 0,
        "the read must reach the armed owner lookup"
    );
    assert_eq!(
        secrets.completed.load(Ordering::SeqCst),
        0,
        "the whole-attempt deadline must cancel Current selection"
    );
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        0,
        "no attempt reaches the server after its deadline"
    );
    // A fresh non-egress invocation forces reconstruction of the completed timeout.
    let started = secrets.started.load(Ordering::SeqCst);
    let revision_reads = secrets.inner.agent_secret_revision_calls();
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
        .await?;
    assert_eq!(secrets.started.load(Ordering::SeqCst), started);
    assert_eq!(secrets.inner.agent_secret_revision_calls(), revision_reads);
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn append_deadline_includes_current_owner_lookup_and_replays_offline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(SlowOwner {
        inner: TestEnvironmentStateService::default(),
        armed: AtomicBool::new(false),
        started: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        // Each lookup fits the 30-second budget; selection and send together do not.
        delay: Duration::from_secs(20),
    });
    secrets.inner.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "test-ds-secret",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::with_executor(
        server,
        &context,
        executor,
        fixture,
        agent_key!("AuthenticatedDurableStreams", "slow-append-owner"),
    )
    .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_writer",
            data_value!(server.url.clone()),
        )
        .await?;
    secrets.armed.store(true, Ordering::SeqCst);

    let result = executor
        .invoke_and_await_agent(&component, &agent, "append_open_writer", data_value!())
        .await?
        .into_typed::<Result<Option<String>, String>>()?;

    assert!(result.unwrap_err().contains("Timeout"));
    assert_eq!(secrets.started.load(Ordering::SeqCst), 2);
    assert_eq!(
        secrets.completed.load(Ordering::SeqCst),
        1,
        "send admission must use only the budget left after Current selection"
    );
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    let started = secrets.started.load(Ordering::SeqCst);
    let revision_reads = secrets.inner.agent_secret_revision_calls();
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
        .await?;
    assert_eq!(secrets.started.load(Ordering::SeqCst), started);
    assert_eq!(secrets.inner.agent_secret_revision_calls(), revision_reads);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

const EVICTION_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, FromSchema)]
enum ReadFailure {
    Timeout,
    PermissionDenied,
    Other { details: String },
}

#[test]
#[timeout("120s")]
async fn unsupported_network_target_returns_permission_denied_and_replays_offline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
    } = StreamFixture::start(deps, last_unique_id, fixture, false, "unsupported-target").await?;

    // The protocol accepts loopback IPv6 URLs, but network permissions cannot represent them.
    // Disable SDK retries so this observes one host attempt and its typed refusal.
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json_once",
            data_value!("http://[::1]:1234/stream", 30_000u64),
        )
        .await?
        .into_typed::<Result<Vec<String>, ReadFailure>>()?;
    assert_eq!(result, Err(ReadFailure::PermissionDenied));
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();

    // Reconstruction replays the refusal before one fresh, supported read reaches the peer.
    let executor = executor.restart(Teardown::Drop).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json_once",
            data_value!(server.url.clone(), 30_000u64),
        )
        .await?
        .into_typed::<Result<Vec<String>, ReadFailure>>()?;
    assert_eq!(result, Ok(super::json_lexemes()));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

#[derive(Debug, Default)]
struct LaggingUsage {
    pressure: Mutex<Option<Option<Instant>>>,
}

impl LaggingUsage {
    fn press(&self) {
        *self.pressure.lock().unwrap() = Some(None);
    }

    fn release_after(&self, delay: Duration) {
        *self.pressure.lock().unwrap() = Some(Some(Instant::now() + delay));
    }

    fn relieve(&self) {
        *self.pressure.lock().unwrap() = None;
    }
}

#[derive(Debug)]
struct LaggingProbe {
    limit_bytes: u64,
    usage: Arc<LaggingUsage>,
}

impl MemoryProbe for LaggingProbe {
    fn snapshot(&self) -> MemorySnapshot {
        let pressed = match *self.usage.pressure.lock().unwrap() {
            None => false,
            Some(None) => true,
            Some(Some(release_at)) => Instant::now() < release_at,
        };
        MemorySnapshot {
            limit_bytes: self.limit_bytes,
            current_bytes: if pressed { self.limit_bytes } else { 0 },
        }
    }
}

async fn idle_victim(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    name: &str,
    url: &str,
) -> anyhow::Result<OwnedAgentId> {
    let agent = agent_key!("ExternalDurableStreams", name);
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            component,
            &agent,
            "consume_json",
            data_value!(url.to_string(), "-1", "catch-up", 0u32),
        )
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, EVICTION_SETTLE_TIMEOUT)
        .await?;
    within(
        EVICTION_SETTLE_TIMEOUT,
        "idle victim becomes evictable",
        async {
            while executor.worker_eviction_class(&id).await != Some(EvictionClass::LoadedIdle) {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    assert!(executor.worker_is_loaded(&id).await);
    Ok(id)
}

async fn read_under_pressure(
    fixture: &StreamFixture,
    usage: &LaggingUsage,
    victim: &OwnedAgentId,
    timeout_ms: u64,
) -> anyhow::Result<Result<Vec<String>, ReadFailure>> {
    usage.press();
    let observe_eviction = async {
        within(
            EVICTION_SETTLE_TIMEOUT,
            "admission evicts idle victim",
            async {
                while fixture.executor.worker_is_loaded(victim).await {
                    tokio::task::yield_now().await;
                }
            },
        )
        .await?;
        usage.release_after(Duration::from_millis(100));
        anyhow::Ok(())
    };
    let read = async {
        fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &fixture.agent,
                "consume_json_once",
                data_value!(fixture.server.url.clone(), timeout_ms),
            )
            .await?
            .into_typed::<Result<Vec<String>, ReadFailure>>()
    };
    let (observed, result) = tokio::join!(observe_eviction, read);
    usage.relieve();
    observed?;
    result
}

#[test]
#[timeout("120s")]
async fn admission_wait_counts_against_the_attempt_deadline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let usage = Arc::new(LaggingUsage::default());
    let probe_usage = usage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(64 * 1024 * 1024 * 1024);
            })),
            create_memory_probe: Some(Arc::new(move |limit_bytes| {
                Box::new(LaggingProbe {
                    limit_bytes,
                    usage: probe_usage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let fixture = StreamFixture::with_executor(
        server,
        &context,
        executor,
        component,
        agent_key!("ExternalDurableStreams", "admission-deadline"),
    )
    .await?;

    let victim = idle_victim(
        &fixture.executor,
        &fixture.component,
        "victim-a",
        &fixture.server.url,
    )
    .await?;
    let result = read_under_pressure(&fixture, &usage, &victim, 10_000).await?;
    assert_eq!(
        result,
        Ok(vec![
            "[7,3]".to_string(),
            "9007199254740993".to_string(),
            r#"{"a":false}"#.to_string()
        ])
    );
    assert_eq!(fixture.server.peer.reads.load(Ordering::SeqCst), 1);

    let victim = idle_victim(
        &fixture.executor,
        &fixture.component,
        "victim-b",
        &fixture.server.url,
    )
    .await?;
    let result = read_under_pressure(&fixture, &usage, &victim, 30).await?;
    assert_eq!(result, Err(ReadFailure::Timeout));
    assert_eq!(
        fixture.server.peer.reads.load(Ordering::SeqCst),
        1,
        "expired admission sends no request"
    );
    Ok(())
}

#[derive(Debug)]
struct LateSnapshot {
    limit_bytes: u64,
    insufficient: bool,
    armed: Arc<AtomicBool>,
    late_polls: Arc<AtomicUsize>,
}

impl MemoryProbe for LateSnapshot {
    fn snapshot(&self) -> MemorySnapshot {
        let armed = self.armed.load(Ordering::Acquire);
        if armed {
            // Model one synchronous admission poll that returns after the attempt deadline.
            // An async sleep would let timeout_at cancel admission before its result is ready.
            std::thread::sleep(Duration::from_millis(80));
            self.late_polls.fetch_add(1, Ordering::AcqRel);
        }
        MemorySnapshot {
            limit_bytes: self.limit_bytes,
            current_bytes: if armed && self.insufficient {
                self.limit_bytes
            } else {
                0
            },
        }
    }
}

async fn check_late_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    insufficient: bool,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let armed = Arc::new(AtomicBool::new(false));
    let late_polls = Arc::new(AtomicUsize::new(0));
    let probe_armed = armed.clone();
    let probe_polls = late_polls.clone();
    let resources = Arc::new(AtomicResourceEntry::new_with_all_limits(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        0,
        u64::MAX,
        7,
        u64::MAX,
        AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
        AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
    ));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(64 * 1024 * 1024 * 1024);
            })),
            resource_limits: Some(Arc::new(SharedResourceLimits(resources.clone()))),
            create_memory_probe: Some(Arc::new(move |limit_bytes| {
                Box::new(LateSnapshot {
                    limit_bytes,
                    insufficient,
                    armed: probe_armed.clone(),
                    late_polls: probe_polls.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let fixture = StreamFixture::with_executor(
        server,
        &context,
        executor,
        component,
        agent_key!("ExternalDurableStreams", "late-admission"),
    )
    .await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "consume_json",
            data_value!(fixture.server.url.clone(), "-1", "catch-up", 0u32),
        )
        .await?;
    assert!(fixture.executor.worker_is_loaded(&fixture.id).await);

    armed.store(true, Ordering::Release);
    let result = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "consume_json_once",
            data_value!(fixture.server.url.clone(), 20u64),
        )
        .await;
    armed.store(false, Ordering::Release);

    assert!(
        late_polls.load(Ordering::Acquire) > 0,
        "admission must complete a poll after the deadline"
    );
    assert_eq!(
        result?.into_typed::<Result<Vec<String>, ReadFailure>>()?,
        Err(ReadFailure::Timeout)
    );
    assert_eq!(
        resources.remaining_http_calls(),
        7,
        "expired admission must not charge HTTP quota"
    );
    assert_eq!(fixture.server.peer.reads.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn late_admission_refusal_returns_timeout(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    check_late_admission(last_unique_id, deps, component, true).await
}

#[test]
#[timeout("120s")]
async fn late_admission_grant_returns_timeout_before_quota(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    check_late_admission(last_unique_id, deps, component, false).await
}
