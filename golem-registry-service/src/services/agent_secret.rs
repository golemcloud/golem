// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::environment::{EnvironmentError, EnvironmentService};
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::agent_secret::{AgentSecretRepo, normalize_destinations};
use crate::repo::model::agent_secrets::{
    AgentSecretAuthExtRevisionRecord, AgentSecretCreationRecord, AgentSecretDestinations,
    AgentSecretRepoError, AgentSecretRevisionRecord,
};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::oauth_secret::OAuthSecretRepo;
use crate::services::decision::{Decisions, environment_target};
use golem_common::model::account::AccountEmail;
use golem_common::model::account::AccountId;
use golem_common::model::agent_secret::{
    AgentSecretCreation, AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, AgentSecretUpdate, CanonicalAgentSecretPath, OAuthDefinition,
    SecretDestination,
};
use golem_common::model::application::ApplicationId;
use golem_common::model::application::ApplicationName;
use golem_common::model::authority::{CatalogOperation, Operation, Resource, Target};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentAgentSecretKeyPathPattern,
    EnvironmentAgentSecretKeySegmentPattern, EnvironmentAgentSecretResourcePattern,
    EnvironmentAgentSecretVerb, PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::schema::SchemaGraph;
use golem_common::schema::agent::reachable_defs;
use golem_common::schema::metadata::TypeId;
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::validation::{validate_graph, validate_value};
use golem_common::{SafeDisplay, error_forwarding};
use golem_mcp_import::oauth;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum AgentSecretError {
    #[error("Agent secret value does not match type: [{rendered_errors}]", rendered_errors = errors.join(", "))]
    AgentSecretValueDoesNotMatchType { errors: Vec<String> },
    #[error("Invalid OAuth-backed secret: {0}")]
    InvalidOAuthSecret(String),
    #[error("The client secret of the OAuth-backed secret {path} leads back to the secret itself")]
    OAuthClientSecretCycle { path: CanonicalAgentSecretPath },
    #[error("Agent secret for path {path} already exists in environment")]
    AgentSecretForPathAlreadyExists { path: CanonicalAgentSecretPath },
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Agent secret {0} not found")]
    AgentSecretNotFound(AgentSecretId),
    #[error("Agent secret for path {path} not found in environment {environment_id}")]
    AgentSecretByPathNotFound {
        environment_id: EnvironmentId,
        path: CanonicalAgentSecretPath,
    },
    #[error("Concurrent update attempt")]
    ConcurrentModification,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

/// The environment of a secret, as today's card check and the decision request name it.
#[derive(Clone, Debug)]
struct SecretOwner {
    account_id: AccountId,
    pattern: EnvironmentOwnerPattern,
    target: Target,
}

impl SecretOwner {
    fn of_environment(environment: &Environment) -> Self {
        Self {
            account_id: environment.owner_account_id,
            pattern: EnvironmentOwnerPattern::Environment {
                account: environment.owner_account_email.clone(),
                application: environment.application_name.clone(),
                environment: environment.name.clone(),
            },
            target: environment_target(
                environment.owner_account_id,
                environment.application_id,
                environment.id,
            ),
        }
    }

    fn of_record(agent_secret: &AgentSecretAuthExtRevisionRecord) -> Self {
        Self {
            account_id: AccountId(agent_secret.owner_account_id),
            pattern: EnvironmentOwnerPattern::Environment {
                account: AccountEmail::new(agent_secret.owner_account_email.clone()),
                application: ApplicationName(agent_secret.application_name.clone()),
                environment: EnvironmentName(agent_secret.environment_name.clone()),
            },
            target: environment_target(
                AccountId(agent_secret.owner_account_id),
                ApplicationId(agent_secret.application_id),
                EnvironmentId(agent_secret.agent_secret.environment_id),
            ),
        }
    }
}

/// The decision's operation for today's check of `verb` on a secret.
pub(crate) fn secret_operation(verb: EnvironmentAgentSecretVerb) -> CatalogOperation {
    match verb {
        EnvironmentAgentSecretVerb::Create => CatalogOperation::CreateSecret,
        EnvironmentAgentSecretVerb::Update => CatalogOperation::UpdateSecret,
        EnvironmentAgentSecretVerb::Delete => CatalogOperation::DeleteSecret,
        EnvironmentAgentSecretVerb::View | EnvironmentAgentSecretVerb::Restore => {
            CatalogOperation::ViewSecret
        }
    }
}

/// Today's card check of `verb` on the secret at `key`.
pub(crate) fn agent_secret_check(
    owner: EnvironmentOwnerPattern,
    key: &CanonicalAgentSecretPath,
    verb: EnvironmentAgentSecretVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentAgentSecret(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: EnvironmentAgentSecretResourcePattern::Key(
            EnvironmentAgentSecretKeyPathPattern {
                segments: key
                    .0
                    .iter()
                    .cloned()
                    .map(EnvironmentAgentSecretKeySegmentPattern::Literal)
                    .collect(),
            },
        ),
    })
}

fn resolve_schema_ref<'a>(graph: &'a SchemaGraph, mut ty: &'a SchemaType) -> &'a SchemaType {
    let mut seen = std::collections::HashSet::new();
    while let SchemaType::Ref { id, .. } = ty {
        if !seen.insert(id.clone()) {
            break;
        }
        match graph.lookup(id) {
            Some(def) => ty = &def.body,
            None => break,
        }
    }
    ty
}

fn validate_agent_secret_value(
    secret_type_graph: &SchemaGraph,
    secret_value: &golem_common::schema::SchemaValue,
) -> Result<(), AgentSecretError> {
    validate_plaintext_agent_secret_type(secret_type_graph)?;

    validate_value(
        secret_type_graph,
        resolve_schema_ref(secret_type_graph, &secret_type_graph.root),
        secret_value,
    )
    .map_err(
        // The raw validation errors can embed the secret plaintext (e.g.
        // `ValueError::UrlInvalid` echoes the offending value), so we surface
        // a generic message instead of the per-error detail.
        |_errors| AgentSecretError::AgentSecretValueDoesNotMatchType {
            errors: vec!["value does not conform to the declared secret type".to_string()],
        },
    )
}

fn validate_oauth_definition(definition: &OAuthDefinition) -> Result<(), AgentSecretError> {
    definition
        .validate()
        .map_err(AgentSecretError::InvalidOAuthSecret)?;
    if oauth::authorization_metadata_urls(&definition.authorization_server).is_err() {
        return Err(AgentSecretError::InvalidOAuthSecret(
            "authorizationServer must be an HTTPS URL without credentials, query or fragment"
                .to_string(),
        ));
    }
    if oauth::https_url(&definition.resource).is_err() {
        return Err(AgentSecretError::InvalidOAuthSecret(
            "resource must be an HTTPS URL without credentials or fragment".to_string(),
        ));
    }
    if oauth::validate_scopes(&definition.scopes).is_err() {
        return Err(AgentSecretError::InvalidOAuthSecret(
            "each scope must be one OAuth scope token, without spaces, quotes or backslashes"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_plaintext_agent_secret_type(
    secret_type_graph: &SchemaGraph,
) -> Result<(), AgentSecretError> {
    if schema_contains_host_managed_capability(secret_type_graph) {
        return Err(AgentSecretError::AgentSecretValueDoesNotMatchType {
            errors: vec![
                "agent secret types are stored as plaintext payload schemas; capability types secret<T> and quota-token are not allowed"
                    .to_string(),
            ],
        });
    }

    Ok(())
}

pub(crate) fn schema_contains_host_managed_capability(graph: &SchemaGraph) -> bool {
    let mut visiting = HashSet::new();
    schema_type_contains_host_managed_capability(graph, &graph.root, &mut visiting)
        || graph.defs.iter().any(|def| {
            schema_type_contains_host_managed_capability(graph, &def.body, &mut visiting)
        })
}

fn schema_type_contains_host_managed_capability(
    graph: &SchemaGraph,
    ty: &SchemaType,
    visiting: &mut HashSet<TypeId>,
) -> bool {
    match ty {
        SchemaType::Ref { id, .. } => {
            if !visiting.insert(id.clone()) {
                return false;
            }
            let contains = graph.lookup(id).is_some_and(|def| {
                schema_type_contains_host_managed_capability(graph, &def.body, visiting)
            });
            visiting.remove(id);
            contains
        }
        SchemaType::Secret { .. }
        | SchemaType::QuotaToken { .. }
        | SchemaType::PermissionCard { .. } => true,
        SchemaType::Record { fields, .. } => fields.iter().any(|field| {
            schema_type_contains_host_managed_capability(graph, &field.body, visiting)
        }),
        SchemaType::Variant { cases, .. } => cases.iter().any(|case| {
            case.payload.as_ref().is_some_and(|payload| {
                schema_type_contains_host_managed_capability(graph, payload, visiting)
            })
        }),
        SchemaType::Tuple { elements, .. } => elements
            .iter()
            .any(|element| schema_type_contains_host_managed_capability(graph, element, visiting)),
        SchemaType::List { element, .. }
        | SchemaType::FixedList { element, .. }
        | SchemaType::Option { inner: element, .. } => {
            schema_type_contains_host_managed_capability(graph, element, visiting)
        }
        SchemaType::Map { key, value, .. } => {
            schema_type_contains_host_managed_capability(graph, key, visiting)
                || schema_type_contains_host_managed_capability(graph, value, visiting)
        }
        SchemaType::Result { spec, .. } => {
            spec.ok
                .as_ref()
                .is_some_and(|ok| schema_type_contains_host_managed_capability(graph, ok, visiting))
                || spec.err.as_ref().is_some_and(|err| {
                    schema_type_contains_host_managed_capability(graph, err, visiting)
                })
        }
        SchemaType::Union { spec, .. } => spec.branches.iter().any(|branch| {
            schema_type_contains_host_managed_capability(graph, &branch.body, visiting)
        }),
        SchemaType::Future { inner, .. } | SchemaType::Stream { inner, .. } => {
            inner.as_ref().is_some_and(|inner| {
                schema_type_contains_host_managed_capability(graph, inner, visiting)
            })
        }
        SchemaType::Bool { .. }
        | SchemaType::S8 { .. }
        | SchemaType::S16 { .. }
        | SchemaType::S32 { .. }
        | SchemaType::S64 { .. }
        | SchemaType::U8 { .. }
        | SchemaType::U16 { .. }
        | SchemaType::U32 { .. }
        | SchemaType::U64 { .. }
        | SchemaType::F32 { .. }
        | SchemaType::F64 { .. }
        | SchemaType::Char { .. }
        | SchemaType::String { .. }
        | SchemaType::Json { .. }
        | SchemaType::Enum { .. }
        | SchemaType::Flags { .. }
        | SchemaType::Text { .. }
        | SchemaType::Binary { .. }
        | SchemaType::Path { .. }
        | SchemaType::Url { .. }
        | SchemaType::Uuid { .. }
        | SchemaType::Datetime { .. }
        | SchemaType::Duration { .. }
        | SchemaType::Quantity { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::graph::SchemaTypeDef;
    use golem_common::schema::schema_type::{QuotaTokenSpec, SecretSpec};
    use test_r::test;

    #[test]
    fn agent_secret_storage_accepts_plaintext_payload_schema() {
        let schema = SchemaGraph::anonymous(SchemaType::string());

        validate_plaintext_agent_secret_type(&schema).unwrap();
    }

    #[test]
    fn agent_secret_value_validation_error_never_echoes_plaintext() {
        use golem_common::schema::schema_type::UrlRestrictions;
        use golem_common::schema::schema_value::SchemaValue;

        let plaintext = "super-secret-plaintext-not-a-url";
        let schema = SchemaGraph::anonymous(SchemaType::url(UrlRestrictions::default()));

        let err = validate_agent_secret_value(
            &schema,
            &SchemaValue::Url {
                url: plaintext.to_string(),
            },
        )
        .expect_err("an invalid url value must be rejected");

        assert!(
            !err.to_string().contains(plaintext),
            "secret plaintext leaked into Display: {err}"
        );
        assert!(
            !err.to_safe_string().contains(plaintext),
            "secret plaintext leaked into SafeDisplay: {}",
            err.to_safe_string()
        );
    }

    #[test]
    fn agent_secret_storage_rejects_secret_capability_schema() {
        let schema = SchemaGraph::anonymous(SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        }));

        assert!(validate_plaintext_agent_secret_type(&schema).is_err());
    }

    #[test]
    fn agent_secret_storage_rejects_nested_quota_token_capability_schema() {
        let schema = SchemaGraph::anonymous(SchemaType::option(SchemaType::quota_token(
            QuotaTokenSpec {
                resource_name: Some("credits".to_string()),
            },
        )));

        assert!(validate_plaintext_agent_secret_type(&schema).is_err());
    }

    #[test]
    fn agent_secret_storage_rejects_unreachable_secret_capability_def() {
        let schema = SchemaGraph {
            defs: vec![SchemaTypeDef {
                id: TypeId::new("api-key-secret"),
                name: None,
                body: SchemaType::secret(SecretSpec {
                    inner: Box::new(SchemaType::string()),
                    category: None,
                }),
            }],
            root: SchemaType::string(),
        };

        assert!(validate_plaintext_agent_secret_type(&schema).is_err());
    }
}

impl SafeDisplay for AgentSecretError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::AgentSecretValueDoesNotMatchType { .. } => self.to_string(),
            Self::InvalidOAuthSecret(_) => self.to_string(),
            Self::OAuthClientSecretCycle { .. } => self.to_string(),
            Self::AgentSecretForPathAlreadyExists { .. } => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::AgentSecretNotFound(_) => self.to_string(),
            Self::AgentSecretByPathNotFound { .. } => self.to_string(),
            Self::ConcurrentModification => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(AgentSecretError, EnvironmentError, AgentSecretRepoError);

pub struct AgentSecretService {
    agent_secret_repo: Arc<dyn AgentSecretRepo>,
    oauth_secret_repo: Arc<dyn OAuthSecretRepo>,
    environment_service: Arc<EnvironmentService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl AgentSecretService {
    pub fn new(
        agent_secret_repo: Arc<dyn AgentSecretRepo>,
        oauth_secret_repo: Arc<dyn OAuthSecretRepo>,
        environment_service: Arc<EnvironmentService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            agent_secret_repo,
            oauth_secret_repo,
            environment_service,
            registry_change_notifier,
            decisions,
        }
    }

    /// Decides `verb` on the secret at `key`, from today's card check.
    async fn authorize_secret(
        &self,
        auth: &AuthCtx,
        owner: &SecretOwner,
        key: &CanonicalAgentSecretPath,
        verb: EnvironmentAgentSecretVerb,
    ) -> Result<(), AuthorizationError> {
        Self::authorize_secret_with(&self.decisions, auth, owner, key, verb).await
    }

    /// [`Self::authorize_secret`] with the decisions that the caller chooses.
    async fn authorize_secret_with(
        decisions: &Decisions,
        auth: &AuthCtx,
        owner: &SecretOwner,
        key: &CanonicalAgentSecretPath,
        verb: EnvironmentAgentSecretVerb,
    ) -> Result<(), AuthorizationError> {
        decisions
            .decide(
                auth,
                Operation::single(
                    secret_operation(verb),
                    Resource::Path(key.0.join("/")),
                    owner.target.clone(),
                ),
                agent_secret_check(owner.pattern.clone(), key, verb),
            )
            .await
            .map(|_| ())
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: AgentSecretCreation,
        destinations: Vec<SecretDestination>,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    AgentSecretError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        let agent_secret_path: CanonicalAgentSecretPath = data.path.into();

        self.authorize_secret(
            auth,
            &SecretOwner::of_environment(&environment),
            &agent_secret_path,
            EnvironmentAgentSecretVerb::Create,
        )
        .await?;

        // The REST DTO is schema-native: the secret type arrives as a
        // `SchemaGraph` and the value (if any) as a `SchemaValue`. Validate
        // the graph is well-formed and that the value conforms to it before
        // persisting.
        let secret_type_graph = data.secret_type;
        validate_graph(&secret_type_graph).map_err(|errors| {
            AgentSecretError::AgentSecretValueDoesNotMatchType {
                errors: errors.iter().map(|e| e.to_string()).collect(),
            }
        })?;
        let secret_type_graph = SchemaGraph {
            defs: reachable_defs(&secret_type_graph, &secret_type_graph.root),
            root: secret_type_graph.root,
        };
        validate_plaintext_agent_secret_type(&secret_type_graph)?;
        let secret_value = data.secret_value;
        if let Some(sv) = &secret_value {
            validate_value(
                &secret_type_graph,
                resolve_schema_ref(&secret_type_graph, &secret_type_graph.root),
                sv,
            )
            .map_err(
                // The raw validation errors can embed the secret plaintext, so
                // we surface a generic message instead of the per-error detail.
                |_errors| AgentSecretError::AgentSecretValueDoesNotMatchType {
                    errors: vec!["value does not conform to the declared secret type".to_string()],
                },
            )?;
        }

        if let Some(definition) = &data.oauth {
            if secret_value.is_some() {
                return Err(AgentSecretError::InvalidOAuthSecret(
                    "it gets its value by consent, so a value cannot be set".to_string(),
                ));
            }
            if !matches!(
                resolve_schema_ref(&secret_type_graph, &secret_type_graph.root),
                SchemaType::String { .. }
            ) {
                return Err(AgentSecretError::InvalidOAuthSecret(
                    "its type must be string".to_string(),
                ));
            }
            validate_oauth_definition(definition)?;
        }

        let record = AgentSecretCreationRecord::new(
            AgentSecretId::new(),
            environment_id,
            AgentSecretOwner::Environment,
            agent_secret_path.clone(),
            secret_type_graph,
            secret_value,
            destinations,
            auth.actor_account_id(),
        );
        let created = match data.oauth {
            Some(definition) => self.oauth_secret_repo.create(record, definition).await,
            None => self.agent_secret_repo.create(record).await,
        };
        let stored_agent_secret = created
            .map_err(|err| match err {
                AgentSecretRepoError::SecretViolatesUniqueness => {
                    AgentSecretError::AgentSecretForPathAlreadyExists {
                        path: agent_secret_path,
                    }
                }
                AgentSecretRepoError::ConcurrentModification => {
                    AgentSecretError::ConcurrentModification
                }
                AgentSecretRepoError::OAuthClientSecretCycle => {
                    AgentSecretError::OAuthClientSecretCycle {
                        path: agent_secret_path,
                    }
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier)
            .try_into()?;

        Ok(stored_agent_secret)
    }

    pub async fn update(
        &self,
        agent_secret_id: AgentSecretId,
        update: AgentSecretUpdate,
        destinations: Option<Vec<SecretDestination>>,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        let (mut agent_secret, _) = self.get_for_update(agent_secret_id, auth).await?;

        if update.current_revision != agent_secret.revision {
            return Err(AgentSecretError::ConcurrentModification);
        };

        let new_definition = match (&agent_secret.oauth, update.oauth) {
            (None, Some(_)) => {
                return Err(AgentSecretError::InvalidOAuthSecret(
                    "a secret with a plain value cannot become OAuth-backed; delete it and create it again"
                        .to_string(),
                ));
            }
            (Some(_), _) if !matches!(update.secret_value, OptionalFieldUpdate::NoChange) => {
                return Err(AgentSecretError::InvalidOAuthSecret(
                    "it gets its value by consent, so its value cannot be set or removed"
                        .to_string(),
                ));
            }
            (Some(oauth), Some(definition)) if !oauth.definition.is_equivalent(&definition) => {
                validate_oauth_definition(&definition)?;
                Some(definition)
            }
            _ => None,
        };

        let destinations = destinations.map(normalize_destinations).transpose()?;
        if matches!(update.secret_value, OptionalFieldUpdate::NoChange)
            && new_definition.is_none()
            && destinations
                .as_ref()
                .is_none_or(|destinations| destinations == &agent_secret.destinations)
        {
            return Ok(agent_secret);
        }

        agent_secret.revision = agent_secret.revision.next()?;

        match update.secret_value {
            OptionalFieldUpdate::NoChange => {}
            OptionalFieldUpdate::Set(new_secret_value) => {
                // The new value is schema-native; validate it against the
                // stored secret's inner type before applying.
                validate_agent_secret_value(&agent_secret.secret_type, &new_secret_value)?;
                agent_secret.secret_value = Some(new_secret_value);
            }
            OptionalFieldUpdate::Unset => {
                agent_secret.secret_value = None;
            }
        }

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);
        let path = agent_secret.path.clone();
        let mut revision = AgentSecretRevisionRecord::from_model(agent_secret, audit)?;
        if let Some(destinations) = destinations {
            revision.destinations = AgentSecretDestinations::Set(destinations);
        }

        let updated = match new_definition {
            Some(definition) => self.oauth_secret_repo.redefine(revision, definition).await,
            None => self.agent_secret_repo.update(revision).await,
        };
        let stored_agent_secret = updated
            .map_err(|err| match err {
                AgentSecretRepoError::ConcurrentModification => {
                    AgentSecretError::ConcurrentModification
                }
                AgentSecretRepoError::OAuthClientSecretCycle => {
                    AgentSecretError::OAuthClientSecretCycle { path }
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier)
            .try_into()?;

        Ok(stored_agent_secret)
    }

    pub async fn update_destinations(
        &self,
        agent_secret_id: AgentSecretId,
        current_revision: AgentSecretRevision,
        destinations: Vec<SecretDestination>,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        self.update(
            agent_secret_id,
            AgentSecretUpdate {
                current_revision,
                secret_value: OptionalFieldUpdate::NoChange,
                oauth: None,
            },
            Some(destinations),
            auth,
        )
        .await
    }

    pub async fn delete(
        &self,
        agent_secret_id: AgentSecretId,
        current_revision: AgentSecretRevision,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        let (mut agent_secret, owner) = self.get_with_environment(agent_secret_id, auth).await?;

        self.authorize_secret(
            auth,
            &owner,
            &agent_secret.path,
            EnvironmentAgentSecretVerb::Delete,
        )
        .await?;

        if agent_secret.revision != current_revision {
            return Err(AgentSecretError::ConcurrentModification);
        }

        agent_secret.revision = current_revision.next()?;
        agent_secret.secret_value = None;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);

        let stored_agent_secret = self
            .agent_secret_repo
            .delete(AgentSecretRevisionRecord::from_model(agent_secret, audit)?)
            .await
            .map_err(|err| match err {
                AgentSecretRepoError::ConcurrentModification => {
                    AgentSecretError::ConcurrentModification
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier)
            .try_into()?;

        Ok(stored_agent_secret)
    }

    pub async fn get(
        &self,
        agent_secret_id: AgentSecretId,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        let (agent_secret, _) = self.get_with_environment(agent_secret_id, auth).await?;
        Ok(agent_secret)
    }

    pub async fn get_in_environment(
        &self,
        environment_id: EnvironmentId,
        path: CanonicalAgentSecretPath,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, AgentSecretError> {
        let owner = self
            .environment_service
            .get_unchecked(environment_id)
            .await
            .map(|environment| SecretOwner::of_environment(&environment))
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    AgentSecretError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;
        self.authorize_secret(auth, &owner, &path, EnvironmentAgentSecretVerb::View)
            .await
            .map_err(|error| {
                error.hide_denial(|| AgentSecretError::AgentSecretByPathNotFound {
                    environment_id,
                    path: path.clone(),
                })
            })?;
        self.agent_secret_repo
            .get_for_environment_and_path(environment_id.0, path.0.clone())
            .await?
            .ok_or(AgentSecretError::AgentSecretByPathNotFound {
                environment_id,
                path,
            })?
            .try_into()
            .map_err(Into::into)
    }

    pub async fn list_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<AgentSecret>, AgentSecretError> {
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    AgentSecretError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        self.list_in_fetched_environment(&environment, auth).await
    }

    pub async fn list_in_fetched_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<AgentSecret>, AgentSecretError> {
        let result = self.list_in_environment_unchecked(environment.id).await?;
        let owner = SecretOwner::of_environment(environment);
        // The listing hands out each secret's value, so each returned row gets its view record.
        // A secret that the caller may not view is left out without a record or a metric.
        let rows = self.decisions.rows();

        let mut visible = Vec::with_capacity(result.len());
        for agent_secret in result {
            match Self::authorize_secret_with(
                &rows,
                auth,
                &owner,
                &agent_secret.path,
                EnvironmentAgentSecretVerb::View,
            )
            .await
            {
                Ok(()) => visible.push(agent_secret),
                // A view whose audit record cannot be written fails the listing.
                Err(error @ AuthorizationError::AuditUnavailable(_)) => return Err(error.into()),
                Err(_) => {}
            }
        }
        Ok(visible)
    }

    // list in environment without checking auth / confirming the environment is not deleted.
    pub async fn list_in_environment_unchecked(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Vec<AgentSecret>, AgentSecretError> {
        let result = self
            .agent_secret_repo
            .get_for_environment(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<_, _>>()?;

        Ok(result)
    }

    pub async fn get_revision_unchecked(
        &self,
        environment_id: EnvironmentId,
        owner: AgentSecretOwner,
        agent_secret_id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        selector: AgentSecretRevisionSelector,
        mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, AgentSecretError> {
        self.agent_secret_repo
            .get_revision(
                environment_id.0,
                &owner,
                agent_secret_id,
                path.0,
                selector,
                mode,
            )
            .await?
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)
    }

    /// Reads a secret that the caller may update, with the account that owns its environment.
    pub(crate) async fn get_for_update(
        &self,
        agent_secret_id: AgentSecretId,
        auth: &AuthCtx,
    ) -> Result<(AgentSecret, AccountId), AgentSecretError> {
        let (agent_secret, owner) = self.get_with_environment(agent_secret_id, auth).await?;
        self.authorize_secret(
            auth,
            &owner,
            &agent_secret.path,
            EnvironmentAgentSecretVerb::Update,
        )
        .await?;
        Ok((agent_secret, owner.account_id))
    }

    async fn get_with_environment(
        &self,
        agent_secret_id: AgentSecretId,
        auth: &AuthCtx,
    ) -> Result<(AgentSecret, SecretOwner), AgentSecretError> {
        let record = self
            .agent_secret_repo
            .get_by_id(agent_secret_id.0)
            .await?
            .ok_or(AgentSecretError::AgentSecretNotFound(agent_secret_id))?;

        let owner = SecretOwner::of_record(&record);
        let agent_secret: AgentSecret = record.agent_secret.try_into()?;
        if agent_secret.owner != AgentSecretOwner::Environment {
            return Err(AgentSecretError::AgentSecretNotFound(agent_secret_id));
        }

        self.authorize_secret(
            auth,
            &owner,
            &agent_secret.path,
            EnvironmentAgentSecretVerb::View,
        )
        .await
        .map_err(|error| {
            error.hide_denial(|| AgentSecretError::AgentSecretNotFound(agent_secret_id))
        })?;

        Ok((agent_secret, owner))
    }
}
