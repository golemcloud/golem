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

use crate::repo::model::audit::{AuditFields, DeletableRevisionAuditFields};
use crate::repo::model::hash::SqlBlake3Hash;
use anyhow::anyhow;
use desert_rust::BinaryCodec;
use golem_common::error_forwarding;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::deployment::DeploymentPlanHttpApiDeploymentEntry;
use golem_common::model::diff;
use golem_common::model::diff::Hashable;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::http_api_deployment::{
    HttpApiDeployment, HttpApiDeploymentAgentOptions, HttpApiDeploymentId,
    HttpApiDeploymentRevision, HttpApiDeploymentScheme,
};
use golem_service_base::repo::Blob;
use golem_service_base::repo::RepoError;
use golem_service_base::repo::SqlDateTime;
use sqlx::FromRow;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum HttpApiDeploymentRepoError {
    #[error("Api deployment violates unique index")]
    ApiDeploymentViolatesUniqueness,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(HttpApiDeploymentRepoError, RepoError);

#[derive(Debug, Clone, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct HttpApiDeploymentData {
    pub scheme: HttpApiDeploymentScheme,
    pub webhooks_prefix: String,
    pub openapi_endpoint_prefix: String,
    pub agents: BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions>,
    pub tools: BTreeMap<
        golem_common::model::tool::ToolName,
        golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions,
    >,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct HttpApiDeploymentRecord {
    pub http_api_deployment_id: Uuid,
    pub environment_id: Uuid,
    pub domain: String,
    #[sqlx(flatten)]
    pub audit: AuditFields,
    pub current_revision_id: i64,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct HttpApiDeploymentRevisionRecord {
    pub http_api_deployment_id: Uuid,
    pub revision_id: i64,
    pub hash: SqlBlake3Hash, // NOTE: set by repo during insert
    #[sqlx(flatten)]
    pub audit: DeletableRevisionAuditFields,

    pub data: Blob<HttpApiDeploymentData>,
}

impl HttpApiDeploymentRevisionRecord {
    pub(in crate::repo) fn for_recreation(
        mut self,
        http_api_deployment_id: Uuid,
        revision_id: i64,
    ) -> Result<Self, HttpApiDeploymentRepoError> {
        let revision: HttpApiDeploymentRevision = revision_id.try_into()?;
        let next_revision_id = revision.next()?.into();

        self.http_api_deployment_id = http_api_deployment_id;
        self.revision_id = next_revision_id;

        Ok(self)
    }

    pub fn creation(
        http_api_deployment_id: HttpApiDeploymentId,
        scheme: HttpApiDeploymentScheme,
        webhooks_prefix: String,
        openapi_endpoint_prefix: String,
        agents: BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions>,
        tools: BTreeMap<
            golem_common::model::tool::ToolName,
            golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions,
        >,
        actor: AccountId,
    ) -> Result<Self, HttpApiDeploymentRepoError> {
        let mut value = Self {
            http_api_deployment_id: http_api_deployment_id.0,
            revision_id: HttpApiDeploymentRevision::INITIAL.into(),
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::new(actor.0),
            data: Blob::new(HttpApiDeploymentData {
                scheme,
                webhooks_prefix,
                openapi_endpoint_prefix,
                agents,
                tools,
            }),
        };
        value.update_hash()?;
        Ok(value)
    }

    pub fn from_model(
        value: HttpApiDeployment,
        audit: DeletableRevisionAuditFields,
    ) -> Result<Self, HttpApiDeploymentRepoError> {
        let mut value = Self {
            http_api_deployment_id: value.id.0,
            revision_id: value.revision.into(),
            hash: SqlBlake3Hash::empty(),
            audit,
            data: Blob::new(HttpApiDeploymentData {
                scheme: value.scheme,
                webhooks_prefix: value.webhooks_prefix,
                openapi_endpoint_prefix: value.openapi_endpoint_prefix,
                agents: value.agents,
                tools: value.tools,
            }),
        };
        value.update_hash()?;
        Ok(value)
    }

    pub fn deletion(
        created_by: Uuid,
        http_api_deployment_id: Uuid,
        current_revision_id: i64,
    ) -> Result<Self, HttpApiDeploymentRepoError> {
        let mut value = Self {
            http_api_deployment_id,
            revision_id: current_revision_id,
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::deletion(created_by),
            data: Blob::new(HttpApiDeploymentData {
                scheme: HttpApiDeploymentScheme::Https,
                webhooks_prefix: "".to_string(),
                openapi_endpoint_prefix: "".to_string(),
                agents: BTreeMap::new(),
                tools: BTreeMap::new(),
            }),
        };
        value.update_hash()?;
        Ok(value)
    }

    pub fn to_diffable(&self) -> diff::HttpApiDeployment {
        diff::HttpApiDeployment {
            scheme: self.data.value().scheme,
            webhooks_prefix: self.data.value().webhooks_prefix.clone(),
            openapi_endpoint_prefix: self.data.value().openapi_endpoint_prefix.clone(),
            tools: self
                .data
                .value()
                .tools
                .iter()
                .map(|(name, options)| (name.to_string(), options.to_diffable()))
                .collect(),
            agents: self
                .data
                .value()
                .agents
                .iter()
                .map(|(k, v)| (k.0.clone(), v.to_diffable()))
                .collect(),
        }
    }

    pub fn update_hash(&mut self) -> Result<(), HttpApiDeploymentRepoError> {
        self.hash = self
            .to_diffable()
            .hash()
            .map_err(|err| HttpApiDeploymentRepoError::InternalError(anyhow!(err)))?
            .into_blake3()
            .into();
        Ok(())
    }

    pub fn with_updated_hash(mut self) -> Result<Self, HttpApiDeploymentRepoError> {
        self.update_hash()?;
        Ok(self)
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct HttpApiDeploymentExtRevisionRecord {
    pub environment_id: Uuid,
    pub domain: String,

    pub entity_created_at: SqlDateTime,

    #[sqlx(flatten)]
    pub revision: HttpApiDeploymentRevisionRecord,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct HttpApiDeploymentAuthExtRevisionRecord {
    #[sqlx(flatten)]
    pub deployment: HttpApiDeploymentExtRevisionRecord,

    pub environment_name: String,
    pub application_name: String,
    pub owner_account_email: String,
}

impl TryFrom<HttpApiDeploymentExtRevisionRecord> for HttpApiDeployment {
    type Error = HttpApiDeploymentRepoError;
    fn try_from(value: HttpApiDeploymentExtRevisionRecord) -> Result<Self, Self::Error> {
        let data = value.revision.data.into_value();
        Ok(Self {
            id: HttpApiDeploymentId(value.revision.http_api_deployment_id),
            revision: value.revision.revision_id.try_into()?,
            environment_id: EnvironmentId(value.environment_id),
            domain: Domain(value.domain),
            hash: value.revision.hash.into(),
            scheme: data.scheme,
            webhooks_prefix: data.webhooks_prefix,
            openapi_endpoint_prefix: data.openapi_endpoint_prefix,
            agents: data.agents,
            tools: data.tools,
            created_at: value.entity_created_at.into(),
        })
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct HttpApiDeploymentRevisionIdentityRecord {
    pub http_api_deployment_id: Uuid,
    pub domain: String,
    pub revision_id: i64,
    pub hash: SqlBlake3Hash,
}

impl TryFrom<HttpApiDeploymentRevisionIdentityRecord> for DeploymentPlanHttpApiDeploymentEntry {
    type Error = RepoError;
    fn try_from(value: HttpApiDeploymentRevisionIdentityRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: HttpApiDeploymentId(value.http_api_deployment_id),
            revision: value.revision_id.try_into()?,
            domain: Domain(value.domain),
            hash: value.hash.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn http_api_deployment_scheme_survives_storage_and_model_conversions() {
        for scheme in [
            HttpApiDeploymentScheme::Http,
            HttpApiDeploymentScheme::Https,
        ] {
            let tools = BTreeMap::from([(
                golem_common::model::tool::ToolName::try_from("ledger").unwrap(),
                golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions {
                    security_scheme: Some(golem_common::model::security_scheme::SecuritySchemeName("login".into())),
                    include: Some(vec!["ledger.post".into()]),
                    exclude: Some(vec!["ledger.close".into()]),
                    routes: Some(BTreeMap::from([("ledger.post".into(), golem_common::model::http_api_deployment::HttpApiDeploymentToolRouteOptions {})])),
                },
            )]);
            let revision = HttpApiDeploymentRevisionRecord::creation(
                HttpApiDeploymentId::new(),
                scheme,
                "/webhooks/".into(),
                "/docs/".into(),
                BTreeMap::new(),
                tools.clone(),
                AccountId::new(),
            )
            .unwrap();
            let bytes = desert_rust::serialize_to_byte_vec(revision.data.value()).unwrap();
            let data: HttpApiDeploymentData = desert_rust::deserialize(&bytes).unwrap();
            assert_eq!(data.scheme, scheme);
            assert_eq!(data.tools, tools);
            let model = HttpApiDeployment::try_from(HttpApiDeploymentExtRevisionRecord {
                environment_id: Uuid::new_v4(),
                domain: "example.com:9006".into(),
                entity_created_at: jiff::Timestamp::now().into(),
                revision: revision.clone(),
            })
            .unwrap();
            assert_eq!(model.scheme, scheme);
            assert_eq!(model.tools, tools);
            assert_eq!(
                model.to_diffable().hash().unwrap(),
                revision.to_diffable().hash().unwrap()
            );
            let restored =
                HttpApiDeploymentRevisionRecord::from_model(model, revision.audit).unwrap();
            assert_eq!(restored.data.value().scheme, scheme);
            assert_eq!(restored.data.value().tools, tools);
            assert_eq!(restored.hash, revision.hash);
        }
    }
}
