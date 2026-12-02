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

use super::*;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{
    AgentSecretOwner, AgentSecretReadMode, AgentSecretRevisionSelector,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::AgentDeploymentDetails;
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use test_r::test;

struct SlowOwner {
    inner: TestEnvironmentStateService,
    armed: AtomicBool,
    started: Notify,
}

#[async_trait::async_trait]
impl EnvironmentStateService for SlowOwner {
    async fn get_environment_owner(
        &self,
        id: EnvironmentId,
    ) -> Result<Option<EnvironmentOwnerPattern>, WorkerExecutorError> {
        if self.armed.load(Ordering::SeqCst) {
            self.started.notify_one();
            tokio::time::sleep(Duration::from_secs(32)).await;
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
        let revision = self
            .inner
            .get_agent_secret_revision(environment, owner, id, path, selector, mode)
            .await;
        // Selection has completed; only the send-time owner lookup is slow.
        self.armed.store(true, Ordering::SeqCst);
        revision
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
        started: Notify::new(),
    });
    secrets.inner.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("test-ds-secret".into())),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "slow-owner");
    executor.start_agent(&component.id, agent.clone()).await?;
    // This fixture uses ReadOptions::default(), whose timeout is 30 seconds.
    // A correct host may leave the SDK retrying subsequent timed-out attempts.
    // Neither that case nor an exhausted retry budget may send an expired attempt.
    tokio::select! {
        result = executor.invoke_and_await_agent(&component, &agent, "read", data_value!(server.url.clone())) => {
            let result = result?.into_typed::<Result<Vec<String>, String>>()?;
            assert!(
                result.is_err(),
                "an expired attempt must not succeed: {result:?}"
            );
        }
        () = async {
            secrets.started.notified().await;
            tokio::time::sleep(Duration::from_secs(35)).await;
        } => {}
    }
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 0);
    Ok(())
}
