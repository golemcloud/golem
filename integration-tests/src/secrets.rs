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

//! Agent secret values in tests.

use golem_client::model::AgentSecretDto;
use golem_common::model::agent_secret::{
    AgentSecretOwner, AgentSecretReadMode, AgentSecretRevisionSelector,
};
use golem_common::schema::{ExternalSchemaValue, SchemaValue};
use golem_service_base::clients::registry::{
    GrpcRegistryService, GrpcRegistryServiceConfig, RegistryService as _,
};
use golem_service_base::grpc::client::GrpcClientConfig;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};

pub fn external(value: SchemaValue) -> ExternalSchemaValue {
    ExternalSchemaValue::try_from(value).unwrap()
}

pub async fn read_secret_value(
    deps: &EnvBasedTestDependencies,
    secret: &AgentSecretDto,
) -> anyhow::Result<Option<SchemaValue>> {
    let registry_service = deps.registry_service();
    let client = GrpcRegistryService::new(&GrpcRegistryServiceConfig {
        host: registry_service.grpc_host(),
        port: registry_service.grpc_port(),
        client_config: GrpcClientConfig::default(),
        invalidation_event_subscriber: Default::default(),
    });
    let revision = client
        .get_agent_secret_revision(
            secret.environment_id,
            AgentSecretOwner::Environment,
            secret.id,
            secret.path.clone(),
            AgentSecretRevisionSelector::Fixed(secret.revision),
            AgentSecretReadMode::Live,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("Expected the agent secret revision to exist"))?;
    Ok(revision.secret_value)
}
