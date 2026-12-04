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

use uuid::Uuid;

use golem_common::model::InvocationId;

use super::*;
use async_trait::async_trait;

use golem_common::model::agent::{AgentTypeName, RegisteredAgentType, ResolvedAgentType};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::auth::TokenSecret;
use golem_common::model::card::Card;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::quota::{ResourceDefinition, ResourceDefinitionId, ResourceName};
use golem_common::model::{AgentId, OplogIndex};
use golem_service_base::clients::registry::{
    RegistryInvalidationHandler, RegistryServiceError, ResourceUsageUpdate,
};
use golem_service_base::custom_api::CompiledRoutes;
use golem_service_base::mcp::CompiledMcp;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_service_base::model::environment::EnvironmentState;
use golem_service_base::model::{AccountResourceLimits, ResourceLimits};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::test;

struct BlockedCardLookup {
    requested: Vec<CardId>,
    release: Arc<tokio::sync::Notify>,
}

struct BlockedCardCreation {
    card_id: CardId,
    release: Arc<tokio::sync::Notify>,
}

struct BlockingRegistryService {
    existing_cards: Arc<RwLock<HashSet<CardId>>>,
    stored_cards: Arc<RwLock<HashMap<CardId, StoredCard>>>,
    lookup_started: tokio::sync::mpsc::UnboundedSender<BlockedCardLookup>,
    creation_committed: Option<tokio::sync::mpsc::UnboundedSender<BlockedCardCreation>>,
}

enum ExistingCards {
    All,
    Fixed(HashSet<CardId>),
    Cards(HashMap<CardId, StoredCard>),
    Shared(Arc<RwLock<HashSet<CardId>>>),
    DelayedFirstShared {
        delayed_call_index: usize,
        existing_cards: Arc<RwLock<HashSet<CardId>>>,
        first_lookup_started: Arc<tokio::sync::Notify>,
        release_first_lookup: Arc<tokio::sync::Notify>,
    },
}

struct TestRegistryService {
    existing_cards: ExistingCards,
    lookup_count: Arc<AtomicUsize>,
    revoke_result: Option<Result<Vec<CardId>, RegistryServiceError>>,
    /// Cards that the registry reports hidden, as for a deleted environment in grace.
    hidden_cards: Arc<RwLock<HashSet<CardId>>>,
}

impl TestRegistryService {
    fn all_existing() -> Self {
        Self {
            existing_cards: ExistingCards::All,
            lookup_count: Arc::new(AtomicUsize::new(0)),
            revoke_result: None,
            hidden_cards: Default::default(),
        }
    }

    fn with_existing(existing_cards: HashSet<CardId>, lookup_count: Arc<AtomicUsize>) -> Self {
        Self {
            existing_cards: ExistingCards::Fixed(existing_cards),
            lookup_count,
            revoke_result: None,
            hidden_cards: Default::default(),
        }
    }

    fn with_cards(cards: Vec<StoredCard>, lookup_count: Arc<AtomicUsize>) -> Self {
        Self {
            existing_cards: ExistingCards::Cards(
                cards
                    .into_iter()
                    .map(|card| (card.card_id(), card))
                    .collect(),
            ),
            lookup_count,
            revoke_result: None,
            hidden_cards: Default::default(),
        }
    }

    fn with_revoked_card_ids(revoked_card_ids: Vec<CardId>) -> Self {
        Self {
            existing_cards: ExistingCards::All,
            lookup_count: Arc::new(AtomicUsize::new(0)),
            revoke_result: Some(Ok(revoked_card_ids)),
            hidden_cards: Default::default(),
        }
    }

    fn with_revoke_error(error: RegistryServiceError, card: StoredCard) -> Self {
        Self {
            existing_cards: ExistingCards::Cards(HashMap::from([(card.card_id(), card)])),
            lookup_count: Arc::new(AtomicUsize::new(0)),
            revoke_result: Some(Err(error)),
            hidden_cards: Default::default(),
        }
    }

    fn with_shared_existing(
        existing_cards: Arc<RwLock<HashSet<CardId>>>,
        lookup_count: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            existing_cards: ExistingCards::Shared(existing_cards),
            lookup_count,
            revoke_result: None,
            hidden_cards: Default::default(),
        }
    }

    fn with_delayed_first_shared_existing(
        existing_cards: Arc<RwLock<HashSet<CardId>>>,
        lookup_count: Arc<AtomicUsize>,
        first_lookup_started: Arc<tokio::sync::Notify>,
        release_first_lookup: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self::with_delayed_shared_existing(
            existing_cards,
            lookup_count,
            first_lookup_started,
            release_first_lookup,
            0,
        )
    }

    fn with_delayed_shared_existing(
        existing_cards: Arc<RwLock<HashSet<CardId>>>,
        lookup_count: Arc<AtomicUsize>,
        first_lookup_started: Arc<tokio::sync::Notify>,
        release_first_lookup: Arc<tokio::sync::Notify>,
        delayed_call_index: usize,
    ) -> Self {
        Self {
            existing_cards: ExistingCards::DelayedFirstShared {
                delayed_call_index,
                existing_cards,
                first_lookup_started,
                release_first_lookup,
            },
            lookup_count,
            revoke_result: None,
            hidden_cards: Default::default(),
        }
    }

    async fn live_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<Vec<StoredCard>, RegistryServiceError> {
        let call_index = self.lookup_count.fetch_add(1, Ordering::SeqCst);
        if let ExistingCards::DelayedFirstShared {
            delayed_call_index,
            existing_cards,
            first_lookup_started,
            release_first_lookup,
        } = &self.existing_cards
            && call_index == *delayed_call_index
        {
            let existing_cards = existing_cards.read().await;
            let snapshot = card_ids
                .into_iter()
                .filter(|card_id| existing_cards.contains(card_id))
                .collect::<Vec<_>>();
            drop(existing_cards);

            first_lookup_started.notify_one();
            release_first_lookup.notified().await;

            return Ok(snapshot.into_iter().map(stored_card).collect());
        }

        if let ExistingCards::Cards(cards) = &self.existing_cards {
            return Ok(card_ids
                .into_iter()
                .filter_map(|card_id| cards.get(&card_id).cloned())
                .collect());
        }

        Ok(self
            .keep_existing(card_ids)
            .await
            .into_iter()
            .map(stored_card)
            .collect())
    }

    async fn keep_existing(&self, card_ids: Vec<CardId>) -> Vec<CardId> {
        match &self.existing_cards {
            ExistingCards::All => card_ids,
            ExistingCards::Fixed(existing_cards) => card_ids
                .into_iter()
                .filter(|card_id| existing_cards.contains(card_id))
                .collect(),
            ExistingCards::Cards(cards) => card_ids
                .into_iter()
                .filter(|card_id| cards.contains_key(card_id))
                .collect(),
            ExistingCards::Shared(existing_cards) => {
                let existing_cards = existing_cards.read().await;
                card_ids
                    .into_iter()
                    .filter(|card_id| existing_cards.contains(card_id))
                    .collect()
            }
            ExistingCards::DelayedFirstShared { existing_cards, .. } => {
                let existing_cards = existing_cards.read().await;
                card_ids
                    .into_iter()
                    .filter(|card_id| existing_cards.contains(card_id))
                    .collect()
            }
        }
    }
}

#[async_trait]
impl RegistryService for TestRegistryService {
    async fn resolve_mcp_import(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
        _: bool,
    ) -> Result<golem_service_base::model::mcp_import::McpImportObservation, RegistryServiceError>
    {
        panic!("unexpected MCP discovery")
    }
    async fn get_mcp_runtime_credential(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
    ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
    {
        panic!("unexpected MCP credential request")
    }
    async fn report_mcp_resource_unauthorized(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
        _: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        panic!("unexpected MCP feedback")
    }
    async fn authenticate_token(
        &self,
        _token: &TokenSecret,
    ) -> Result<AuthCtx, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_limits(
        &self,
        _account_id: golem_common::model::account::AccountId,
        _metering: golem_service_base::clients::registry::ResourceUsageMetering,
    ) -> Result<ResourceLimits, RegistryServiceError> {
        unimplemented!()
    }

    async fn update_worker_connection_limit(
        &self,
        _account_id: golem_common::model::account::AccountId,
        _agent_id: &AgentId,
        _added: bool,
    ) -> Result<(), RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_update_resource_usage(
        &self,
        _updates: HashMap<golem_common::model::account::AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_get_existing_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<Vec<CardId>, RegistryServiceError> {
        self.lookup_count.fetch_add(1, Ordering::SeqCst);
        Ok(self.keep_existing(card_ids).await)
    }

    async fn batch_get_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<BatchCards, RegistryServiceError> {
        let hidden_cards = self.hidden_cards.read().await.clone();
        let (hidden, requested): (Vec<_>, Vec<_>) = card_ids
            .into_iter()
            .partition(|card_id| hidden_cards.contains(card_id));
        Ok(BatchCards {
            cards: self.live_cards(requested).await?,
            hidden,
        })
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        _provenance: CardManagedByRuntimeDerived,
    ) -> Result<StoredCard, RegistryServiceError> {
        Ok(card)
    }

    async fn revoke_card(&self, card_id: CardId) -> Result<Vec<CardId>, RegistryServiceError> {
        self.revoke_result.clone().unwrap_or_else(|| {
            Err(RegistryServiceError::NotFound(format!(
                "permission card {card_id} not found"
            )))
        })
    }

    async fn download_component(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_component_metadata(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_deployed_component_metadata(
        &self,
        _component_id: ComponentId,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_deployed_component_revisions(
        &self,
        _component_id: ComponentId,
    ) -> Result<Vec<Component>, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_component(
        &self,
        _resolving_account_id: golem_common::model::account::AccountId,
        _resolving_application_id: ApplicationId,
        _resolving_environment_id: EnvironmentId,
        _component_slug: &str,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_agent_types(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_type(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
        _name: &AgentTypeName,
    ) -> Result<RegisteredAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_agent_type_by_names(
        &self,
        _app_name: &ApplicationName,
        _environment_name: &EnvironmentName,
        _agent_type_name: &AgentTypeName,
        _deployment_revision: Option<DeploymentRevision>,
        _owner_account_email: Option<&str>,
        _auth_ctx: &AuthCtx,
    ) -> Result<ResolvedAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_routes_for_domain(
        &self,
        _domain: &Domain,
    ) -> Result<CompiledRoutes, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_compiled_mcps_for_domain(
        &self,
        _domain: &Domain,
    ) -> Result<CompiledMcp, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_current_environment_state(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_secret_revision(
        &self,
        _environment_id: EnvironmentId,
        _owner: golem_common::model::agent_secret::AgentSecretOwner,
        _agent_secret_id: golem_common::model::agent_secret::AgentSecretId,
        _path: golem_common::model::agent_secret::CanonicalAgentSecretPath,
        _selector: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        _mode: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<Option<golem_service_base::model::agent_secret::AgentSecret>, RegistryServiceError>
    {
        unimplemented!()
    }

    async fn get_resource_definition_by_id(
        &self,
        _resource_definition_id: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_definition_by_name(
        &self,
        _environment_id: EnvironmentId,
        _resource_name: ResourceName,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn subscribe_registry_invalidations(
        &self,
        _last_seen_event_id: Option<u64>,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            golem_common::model::agent::RegistryInvalidationEvent,
                            RegistryServiceError,
                        >,
                    > + Send,
            >,
        >,
        RegistryServiceError,
    > {
        unimplemented!()
    }

    async fn run_registry_invalidation_event_subscriber(
        &self,
        _service_name: &'static str,
        _shutdown_token: Option<tokio_util::sync::CancellationToken>,
        _handler: Arc<dyn RegistryInvalidationHandler>,
    ) {
        unimplemented!()
    }
}

#[async_trait]
impl RegistryService for BlockingRegistryService {
    async fn resolve_mcp_import(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
        _: bool,
    ) -> Result<golem_service_base::model::mcp_import::McpImportObservation, RegistryServiceError>
    {
        panic!("unexpected MCP discovery")
    }
    async fn get_mcp_runtime_credential(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
    ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
    {
        panic!("unexpected MCP credential request")
    }
    async fn report_mcp_resource_unauthorized(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
        _: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        panic!("unexpected MCP feedback")
    }
    async fn authenticate_token(
        &self,
        _token: &TokenSecret,
    ) -> Result<AuthCtx, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_limits(
        &self,
        _account_id: golem_common::model::account::AccountId,
        _metering: golem_service_base::clients::registry::ResourceUsageMetering,
    ) -> Result<ResourceLimits, RegistryServiceError> {
        unimplemented!()
    }

    async fn update_worker_connection_limit(
        &self,
        _account_id: golem_common::model::account::AccountId,
        _agent_id: &AgentId,
        _added: bool,
    ) -> Result<(), RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_update_resource_usage(
        &self,
        _updates: HashMap<golem_common::model::account::AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_get_existing_cards(
        &self,
        _card_ids: Vec<CardId>,
    ) -> Result<Vec<CardId>, RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_get_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<BatchCards, RegistryServiceError> {
        let snapshot = {
            let existing_cards = self.existing_cards.read().await;
            let stored_cards = self.stored_cards.read().await;
            card_ids
                .iter()
                .copied()
                .filter(|card_id| existing_cards.contains(card_id))
                .map(|card_id| {
                    stored_cards
                        .get(&card_id)
                        .cloned()
                        .unwrap_or_else(|| stored_card(card_id))
                })
                .collect::<Vec<_>>()
        };
        let release = Arc::new(tokio::sync::Notify::new());
        self.lookup_started
            .send(BlockedCardLookup {
                requested: card_ids,
                release: release.clone(),
            })
            .unwrap();
        release.notified().await;
        Ok(BatchCards {
            cards: snapshot,
            hidden: Vec::new(),
        })
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        _provenance: CardManagedByRuntimeDerived,
    ) -> Result<StoredCard, RegistryServiceError> {
        let card_id = card.card_id();
        self.existing_cards.write().await.insert(card_id);
        self.stored_cards
            .write()
            .await
            .insert(card_id, card.clone());
        if let Some(creation_committed) = &self.creation_committed {
            let release = Arc::new(tokio::sync::Notify::new());
            creation_committed
                .send(BlockedCardCreation {
                    card_id,
                    release: release.clone(),
                })
                .unwrap();
            release.notified().await;
        }
        Ok(card)
    }

    async fn download_component(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_component_metadata(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_deployed_component_metadata(
        &self,
        _component_id: ComponentId,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_deployed_component_revisions(
        &self,
        _component_id: ComponentId,
    ) -> Result<Vec<Component>, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_component(
        &self,
        _resolving_account_id: golem_common::model::account::AccountId,
        _resolving_application_id: ApplicationId,
        _resolving_environment_id: EnvironmentId,
        _component_slug: &str,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_agent_types(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_type(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
        _name: &AgentTypeName,
    ) -> Result<RegisteredAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_agent_type_by_names(
        &self,
        _app_name: &ApplicationName,
        _environment_name: &EnvironmentName,
        _agent_type_name: &AgentTypeName,
        _deployment_revision: Option<DeploymentRevision>,
        _owner_account_email: Option<&str>,
        _auth_ctx: &AuthCtx,
    ) -> Result<ResolvedAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_routes_for_domain(
        &self,
        _domain: &Domain,
    ) -> Result<CompiledRoutes, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_compiled_mcps_for_domain(
        &self,
        _domain: &Domain,
    ) -> Result<CompiledMcp, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_current_environment_state(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_secret_revision(
        &self,
        _environment_id: EnvironmentId,
        _owner: golem_common::model::agent_secret::AgentSecretOwner,
        _agent_secret_id: golem_common::model::agent_secret::AgentSecretId,
        _path: golem_common::model::agent_secret::CanonicalAgentSecretPath,
        _selector: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        _mode: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<Option<golem_service_base::model::agent_secret::AgentSecret>, RegistryServiceError>
    {
        unimplemented!()
    }

    async fn get_resource_definition_by_id(
        &self,
        _resource_definition_id: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_definition_by_name(
        &self,
        _environment_id: EnvironmentId,
        _resource_name: ResourceName,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn subscribe_registry_invalidations(
        &self,
        _last_seen_event_id: Option<u64>,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            golem_common::model::agent::RegistryInvalidationEvent,
                            RegistryServiceError,
                        >,
                    > + Send,
            >,
        >,
        RegistryServiceError,
    > {
        unimplemented!()
    }

    async fn run_registry_invalidation_event_subscriber(
        &self,
        _service_name: &'static str,
        _shutdown_token: Option<tokio_util::sync::CancellationToken>,
        _handler: Arc<dyn RegistryInvalidationHandler>,
    ) {
        unimplemented!()
    }
}

fn service() -> CardServiceDefault {
    CardServiceDefault::new(Arc::new(TestRegistryService::all_existing()))
}

fn stored_card(card_id: CardId) -> StoredCard {
    stored_card_with_parents(card_id, Vec::new())
}

fn stored_card_with_parents(card_id: CardId, parent_ids: Vec<CardId>) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id,
        parent_ids,
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

#[test]
async fn ancestor_lookup_handles_diamond_graph() {
    let root = CardId::new();
    let left = CardId::new();
    let right = CardId::new();
    let leaf = CardId::new();
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        vec![
            stored_card(root),
            stored_card_with_parents(left, vec![root]),
            stored_card_with_parents(right, vec![root]),
        ],
        lookup_count.clone(),
    )));
    let leaf = stored_card_with_parents(leaf, vec![left, right]);
    let mut expected = vec![root, left, right, leaf.card_id()];
    expected.sort_unstable();

    assert_eq!(
        service
            .live_ancestor_ids_including_self(&leaf)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(lookup_count.load(Ordering::SeqCst), 2);
}

fn assert_live(states: &HashMap<CardId, CardState>, card_id: CardId) {
    assert!(
        matches!(states.get(&card_id), Some(CardState::Live(card)) if card.card_id() == card_id)
    );
}

fn assert_revoked(states: &HashMap<CardId, CardState>, card_id: CardId) {
    assert_eq!(states.get(&card_id), Some(&CardState::Revoked));
}

async fn expect_blocked_lookup(
    lookup_started: &mut tokio::sync::mpsc::UnboundedReceiver<BlockedCardLookup>,
    expected: &[CardId],
) -> Arc<tokio::sync::Notify> {
    let lookup = lookup_started.recv().await.unwrap();
    assert_eq!(
        lookup.requested.into_iter().collect::<BTreeSet<_>>(),
        expected.iter().copied().collect::<BTreeSet<_>>()
    );
    lookup.release
}

#[test]
async fn noop_card_service_reports_no_revoked_cards() {
    let service = NoopCardService;
    let revoked = CardId::new();

    assert!(!matches!(
        service
            .check_cards(vec![revoked])
            .await
            .unwrap()
            .get(&revoked),
        Some(CardState::Revoked)
    ));
}

fn scope_card_with_roots(mut root_card_ids: Vec<CardId>) -> ScopeCard {
    root_card_ids.sort_unstable();
    ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids,
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    }
}

#[test]
async fn scope_card_admission_requires_and_accepts_all_live_roots() {
    let first = CardId::new();
    let second = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        vec![stored_card(first), stored_card(second)],
        Arc::new(AtomicUsize::new(0)),
    )));

    validate_scope_card(&service, &scope_card_with_roots(vec![first, second]))
        .await
        .unwrap();
}

#[test]
async fn scope_card_admission_rejects_a_revoked_root() {
    let live = CardId::new();
    let revoked = CardId::new();
    let service = service();
    service.record_revoked_cards(&[revoked]).await;

    let error = validate_scope_card(&service, &scope_card_with_roots(vec![live, revoked]))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        WorkerExecutorError::PermissionDenied { details }
            if details.starts_with("card-revoked:") && details.contains(&revoked.to_string())
    ));
}

#[test]
async fn scope_card_admission_negatively_caches_a_registry_missing_root() {
    let live = CardId::new();
    let missing = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        vec![stored_card(live)],
        Arc::new(AtomicUsize::new(0)),
    )));

    let error = validate_scope_card(&service, &scope_card_with_roots(vec![live, missing]))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        WorkerExecutorError::PermissionDenied { details }
            if details.starts_with("card-revoked:") && details.contains(&missing.to_string())
    ));
    assert_eq!(
        service
            .check_cards(vec![missing])
            .await
            .unwrap()
            .get(&missing),
        Some(&CardState::Revoked)
    );
}

struct FailingCardService;

#[async_trait]
#[golem_async_trait::region_simple]
impl CardService for FailingCardService {
    async fn record_revoked_cards(&self, _card_ids: &[CardId]) {}

    async fn check_cards(
        &self,
        _card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        Err(WorkerExecutorError::runtime("registry unavailable"))
    }
}

#[test]
async fn scope_card_admission_propagates_liveness_service_errors() {
    let error = validate_scope_card(
        &FailingCardService,
        &scope_card_with_roots(vec![CardId::new()]),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, WorkerExecutorError::Runtime { .. }));
}

struct OmittingCardService;

#[async_trait]
#[golem_async_trait::region_simple]
impl CardService for OmittingCardService {
    async fn record_revoked_cards(&self, _card_ids: &[CardId]) {}

    async fn check_cards(
        &self,
        _card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        Ok(HashMap::new())
    }
}

#[test]
async fn scope_card_admission_rejects_an_omitted_root_as_unverifiable() {
    let root = CardId::new();
    let error = validate_scope_card(&OmittingCardService, &scope_card_with_roots(vec![root]))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        WorkerExecutorError::PermissionDenied { details }
            if details.starts_with("not-permitted:") && details.contains(&root.to_string())
    ));
}

#[test]
async fn record_revoked_cards_caches_revocation() {
    let service = service();
    let card_id = CardId::new();

    service.record_revoked_cards(&[card_id]).await;

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
}

#[test]
async fn registry_revoke_result_immediately_invalidates_the_full_cascade() {
    let target_id = CardId::new();
    let descendant_id = CardId::new();
    let revoked_card_ids = vec![target_id, descendant_id];
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_revoked_card_ids(
        revoked_card_ids.clone(),
    )));

    assert_eq!(
        service.revoke_card(target_id).await.unwrap(),
        CardRevokeResult::Revoked(revoked_card_ids)
    );
    let states = service
        .check_cards(vec![target_id, descendant_id])
        .await
        .unwrap();
    assert_revoked(&states, target_id);
    assert_revoked(&states, descendant_id);
}

#[test]
async fn missing_registry_revoke_target_is_a_cached_typed_revocation() {
    let target_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::new(),
        Arc::new(AtomicUsize::new(0)),
    )));

    assert!(matches!(
        service.revoke_card(target_id).await.unwrap(),
        CardRevokeResult::AlreadyRevoked(_)
    ));
    assert_revoked(
        &service.check_cards(vec![target_id]).await.unwrap(),
        target_id,
    );
}

#[test]
async fn concurrent_revoke_failure_does_not_claim_or_cache_revocation() {
    let target = stored_card(CardId::new());
    let target_id = target.card_id();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_revoke_error(
        RegistryServiceError::AlreadyExists("concurrent update".to_string()),
        target,
    )));

    let result = service.revoke_card(target_id).await;
    let states = service.check_cards(vec![target_id]).await.unwrap();
    assert!(
        result.is_err()
            && matches!(states.get(&target_id), Some(CardState::Live(card)) if card.card_id() == target_id),
        "a concurrent failure does not prove that the target was revoked: result={result:?}, state={:?}",
        states.get(&target_id)
    );
}

#[test]
async fn created_runtime_card_is_immediately_cached_as_live() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card = stored_card(CardId::new());
    let card_id = card.card_id();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        Vec::new(),
        lookup_count.clone(),
    )));
    let provenance = CardManagedByRuntimeDerived {
        environment_id: EnvironmentId::new(),
        agent_id: AgentId::from_parts(7, 1),
        invocation_key: test_invocation_id("derive-test".to_string()),
        oplog_index: OplogIndex::from_u64(42),
    };

    assert_eq!(
        service
            .create_runtime_card(card.clone(), provenance)
            .await
            .unwrap(),
        RuntimeCardCreation::Created(Box::new(card))
    );
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 0);
}

#[test]
async fn stale_missing_lookup_cannot_revoke_concurrently_created_runtime_card() {
    let card = stored_card(CardId::new());
    let card_id = card.card_id();
    let existing_cards = Arc::new(RwLock::new(HashSet::new()));
    let stored_cards = Arc::new(RwLock::new(HashMap::new()));
    let (lookup_started, mut lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards,
        stored_cards,
        lookup_started,
        creation_committed: None,
    })));

    let lookup = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![card_id]).await.unwrap() }
    });
    let release_lookup = expect_blocked_lookup(&mut lookup_started_rx, &[card_id]).await;

    service
        .create_runtime_card(
            card,
            CardManagedByRuntimeDerived {
                environment_id: EnvironmentId::new(),
                agent_id: AgentId::from_parts(7, 2),
                invocation_key: test_invocation_id("concurrent-derive".to_string()),
                oplog_index: OplogIndex::from_u64(42),
            },
        )
        .await
        .unwrap();
    release_lookup.notify_one();

    let _ = lookup.await.unwrap();
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
}

#[test]
async fn revocation_after_runtime_creation_commit_wins_over_delayed_response() {
    let card = stored_card(CardId::new());
    let card_id = card.card_id();
    let (lookup_started, _lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let (creation_committed, mut creation_committed_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards: Arc::new(RwLock::new(HashSet::new())),
        stored_cards: Arc::new(RwLock::new(HashMap::new())),
        lookup_started,
        creation_committed: Some(creation_committed),
    })));
    let provenance = CardManagedByRuntimeDerived {
        environment_id: EnvironmentId::new(),
        agent_id: AgentId::from_parts(7, 3),
        invocation_key: test_invocation_id("delayed-create-response".to_string()),
        oplog_index: OplogIndex::from_u64(42),
    };

    let creation = tokio::spawn({
        let service = service.clone();
        async move { service.create_runtime_card(card, provenance).await.unwrap() }
    });
    let blocked_creation = creation_committed_rx.recv().await.unwrap();
    assert_eq!(blocked_creation.card_id, card_id);

    service.record_revoked_cards(&[card_id]).await;
    blocked_creation.release.notify_one();
    creation.await.unwrap();

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
}

#[test]
async fn successful_runtime_creation_supersedes_cached_missing_state() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card = stored_card(CardId::new());
    let card_id = card.card_id();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        Vec::new(),
        lookup_count,
    )));

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    service
        .create_runtime_card(
            card,
            CardManagedByRuntimeDerived {
                environment_id: EnvironmentId::new(),
                agent_id: AgentId::from_parts(7, 4),
                invocation_key: test_invocation_id("post-lookup-derive".to_string()),
                oplog_index: OplogIndex::from_u64(42),
            },
        )
        .await
        .unwrap();

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
}

#[test]
async fn known_live_card_skips_repeated_registry_lookup() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);

    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn checked_card_is_cached_as_known_live_without_interested_agents() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);

    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn check_cards_returns_live_card_data() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn expired_card_is_not_reported_live() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let expired_card = StoredCard::Concrete(Card {
        expires_at: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)),
        ..match stored_card(card_id) {
            StoredCard::Concrete(card) => card,
            StoredCard::Polymorphic(_) => unreachable!(),
        }
    });
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_cards(
        vec![expired_card],
        lookup_count.clone(),
    )));

    let states = service.check_cards(vec![card_id]).await.unwrap();

    assert_revoked(&states, card_id);
}

#[test]
async fn check_cards_reuses_cached_live_card_data() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);

    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn revocation_without_interested_agents_invalidates_known_live_card() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    service.record_revoked_cards(&[card_id]).await;

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn revocation_invalidates_known_live_card() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    service.record_revoked_cards(&[card_id]).await;

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
}

#[test]
async fn invalidate_all_drops_live_cache_and_rediscovers_revocation() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::from([card_id])));
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_shared_existing(
        existing_cards.clone(),
        lookup_count.clone(),
    )));

    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 1);

    // The card is revoked at the registry during a cursor gap.
    existing_cards.write().await.remove(&card_id);

    service.invalidate_all().await;

    // The flushed live cache forces a re-fetch, which rediscovers the revocation.
    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 2);
}

#[test]
async fn a_hidden_card_is_unknown_until_the_restore_and_is_not_recorded_as_revoked() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::new()));
    let registry =
        TestRegistryService::with_shared_existing(existing_cards.clone(), lookup_count.clone());
    let hidden_cards = registry.hidden_cards.clone();
    hidden_cards.write().await.insert(card_id);
    let service = CardServiceDefault::new(Arc::new(registry));

    let during_grace = service.check_cards(vec![card_id]).await.unwrap();
    let again_during_grace = service.check_cards(vec![card_id]).await.unwrap();
    let revoke = service.revoke_card(card_id).await.unwrap();
    hidden_cards.write().await.remove(&card_id);
    existing_cards.write().await.insert(card_id);
    let after_restore = service.check_cards(vec![card_id]).await.unwrap();

    assert!(
        matches!(during_grace.get(&card_id), Some(CardState::Unknown)),
        "a hidden card is neither live nor revoked, got {during_grace:?}"
    );
    assert!(matches!(
        again_during_grace.get(&card_id),
        Some(CardState::Unknown)
    ));
    assert!(
        matches!(revoke, CardRevokeResult::NotPermitted(_)),
        "a revoke that finds no card must not record a hidden card as revoked, got {revoke:?}"
    );
    assert_eq!(
        lookup_count.load(Ordering::SeqCst),
        4,
        "the two checks in grace, the lookup inside the revoke and the check after the restore \
         each ask the registry, because a hidden card is not cached"
    );
    assert_live(&after_restore, card_id);

    // The registry answers this revoke with not found while the lookup finds the card live, as
    // when a restore commits between the registry revoke and the lookup.
    let revoke_after_restore = service.revoke_card(card_id).await.unwrap();
    assert!(
        matches!(revoke_after_restore, CardRevokeResult::NotPermitted(_)),
        "a revoke that finds no card must not record a live card as revoked, got {revoke_after_restore:?}"
    );
    assert_live(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
}

#[test]
async fn invalidate_all_keeps_revoked_entries_without_refetch() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let service = CardServiceDefault::new(Arc::new(TestRegistryService::with_existing(
        HashSet::from([card_id]),
        lookup_count.clone(),
    )));

    service.record_revoked_cards(&[card_id]).await;
    service.invalidate_all().await;

    assert_revoked(&service.check_cards(vec![card_id]).await.unwrap(), card_id);
    assert_eq!(lookup_count.load(Ordering::SeqCst), 0);
}

#[test]
async fn invalidate_all_is_not_undone_by_in_flight_live_lookup() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::from([card_id])));
    let first_lookup_started = Arc::new(tokio::sync::Notify::new());
    let release_first_lookup = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(CardServiceDefault::new(Arc::new(
        TestRegistryService::with_delayed_first_shared_existing(
            existing_cards.clone(),
            lookup_count.clone(),
            first_lookup_started.clone(),
            release_first_lookup.clone(),
        ),
    )));

    let in_flight_lookup = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![card_id]).await.unwrap() }
    });
    first_lookup_started.notified().await;

    service.invalidate_all().await;
    existing_cards.write().await.remove(&card_id);

    release_first_lookup.notify_one();
    let _ = in_flight_lookup.await.unwrap();

    let states = service.check_cards(vec![card_id]).await.unwrap();
    assert_eq!(
        lookup_count.load(Ordering::SeqCst),
        2,
        "check_cards after invalidate_all must re-fetch even if a stale live lookup completed after invalidation"
    );
    assert_revoked(&states, card_id);
}

#[test]
async fn check_cards_honors_revocation_recorded_during_invalidated_mixed_fetch() {
    let lookup_count = Arc::new(AtomicUsize::new(0));
    let cached_card_id = CardId::new();
    let fetched_card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::from([
        cached_card_id,
        fetched_card_id,
    ])));
    let first_lookup_started = Arc::new(tokio::sync::Notify::new());
    let release_first_lookup = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(CardServiceDefault::new(Arc::new(
        TestRegistryService::with_delayed_shared_existing(
            existing_cards.clone(),
            lookup_count.clone(),
            first_lookup_started.clone(),
            release_first_lookup.clone(),
            1,
        ),
    )));

    assert_live(
        &service.check_cards(vec![cached_card_id]).await.unwrap(),
        cached_card_id,
    );

    let in_flight_lookup = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .check_cards(vec![cached_card_id, fetched_card_id])
                .await
                .unwrap()
        }
    });
    first_lookup_started.notified().await;

    service.invalidate_all().await;
    service.record_revoked_cards(&[cached_card_id]).await;

    release_first_lookup.notify_one();
    let states = in_flight_lookup.await.unwrap();

    assert_revoked(&states, cached_card_id);
}

#[test]
async fn exhausted_generation_retries_do_not_return_invalidated_cached_live_hit() {
    let cached_card_id = CardId::new();
    let fetched_card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::from([
        cached_card_id,
        fetched_card_id,
    ])));
    let (lookup_started, mut lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards: existing_cards.clone(),
        stored_cards: Arc::new(RwLock::new(HashMap::new())),
        lookup_started,
        creation_committed: None,
    })));

    let precache = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![cached_card_id]).await.unwrap() }
    });
    expect_blocked_lookup(&mut lookup_started_rx, &[cached_card_id])
        .await
        .notify_one();
    assert_live(&precache.await.unwrap(), cached_card_id);

    let mixed_lookup = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .check_cards(vec![cached_card_id, fetched_card_id])
                .await
                .unwrap()
        }
    });

    for _ in 0..7 {
        let blocked_mixed_lookup =
            expect_blocked_lookup(&mut lookup_started_rx, &[fetched_card_id]).await;

        service.invalidate_all().await;

        let repopulate_cached_card = tokio::spawn({
            let service = service.clone();
            async move { service.check_cards(vec![cached_card_id]).await.unwrap() }
        });
        expect_blocked_lookup(&mut lookup_started_rx, &[cached_card_id])
            .await
            .notify_one();
        assert_live(&repopulate_cached_card.await.unwrap(), cached_card_id);

        blocked_mixed_lookup.notify_one();
    }

    let final_blocked_mixed_lookup =
        expect_blocked_lookup(&mut lookup_started_rx, &[fetched_card_id]).await;
    service.invalidate_all().await;
    existing_cards.write().await.remove(&cached_card_id);
    final_blocked_mixed_lookup.notify_one();

    let states = mixed_lookup.await.unwrap();
    assert!(
        !matches!(states.get(&cached_card_id), Some(CardState::Live(_))),
        "invalidated cached live hit was returned without being revalidated: {states:?}"
    );
}

#[test]
async fn exhausted_generation_retries_do_not_return_final_fetch_live_from_before_invalidation() {
    let card_id = CardId::new();
    let existing_cards = Arc::new(RwLock::new(HashSet::from([card_id])));
    let (lookup_started, mut lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards: existing_cards.clone(),
        stored_cards: Arc::new(RwLock::new(HashMap::new())),
        lookup_started,
        creation_committed: None,
    })));

    let lookup = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![card_id]).await.unwrap() }
    });

    for _ in 0..7 {
        let blocked_lookup = expect_blocked_lookup(&mut lookup_started_rx, &[card_id]).await;
        service.invalidate_all().await;
        blocked_lookup.notify_one();
    }

    let final_blocked_lookup = expect_blocked_lookup(&mut lookup_started_rx, &[card_id]).await;
    existing_cards.write().await.remove(&card_id);
    service.invalidate_all().await;
    final_blocked_lookup.notify_one();

    let states = lookup.await.unwrap();
    assert!(
        !matches!(states.get(&card_id), Some(CardState::Live(_))),
        "final fetch taken before invalidate_all was returned as live after invalidation: {states:?}"
    );
}

#[test]
async fn exhausted_generation_retries_report_expired_fetched_card_as_revoked() {
    let card_id = CardId::new();
    let expired_card = StoredCard::Concrete(Card {
        expires_at: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)),
        ..match stored_card(card_id) {
            StoredCard::Concrete(card) => card,
            StoredCard::Polymorphic(_) => unreachable!(),
        }
    });
    let existing_cards = Arc::new(RwLock::new(HashSet::from([card_id])));
    let (lookup_started, mut lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards,
        stored_cards: Arc::new(RwLock::new(HashMap::from([(card_id, expired_card)]))),
        lookup_started,
        creation_committed: None,
    })));

    let lookup = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![card_id]).await.unwrap() }
    });

    for _ in 0..8 {
        let blocked_lookup = expect_blocked_lookup(&mut lookup_started_rx, &[card_id]).await;
        service.invalidate_all().await;
        blocked_lookup.notify_one();
    }

    let states = lookup.await.unwrap();
    assert_revoked(&states, card_id);
}

#[test]
async fn exhausted_generation_retries_do_not_return_expired_cached_live_card() {
    let cached_card_id = CardId::new();
    let fetched_card_id = CardId::new();
    let expires_at = jiff::Timestamp::now() + jiff::SignedDuration::from_millis(300);
    let cached_card = StoredCard::Concrete(Card {
        expires_at: Some(expires_at),
        ..match stored_card(cached_card_id) {
            StoredCard::Concrete(card) => card,
            StoredCard::Polymorphic(_) => unreachable!(),
        }
    });
    let existing_cards = Arc::new(RwLock::new(HashSet::from([
        cached_card_id,
        fetched_card_id,
    ])));
    let stored_cards = Arc::new(RwLock::new(HashMap::from([(
        cached_card_id,
        cached_card.clone(),
    )])));
    let (lookup_started, mut lookup_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let service = Arc::new(CardServiceDefault::new(Arc::new(BlockingRegistryService {
        existing_cards: existing_cards.clone(),
        stored_cards: stored_cards.clone(),
        lookup_started,
        creation_committed: None,
    })));

    let precache = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![cached_card_id]).await.unwrap() }
    });
    expect_blocked_lookup(&mut lookup_started_rx, &[cached_card_id])
        .await
        .notify_one();
    assert_live(&precache.await.unwrap(), cached_card_id);

    let mixed_lookup = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .check_cards(vec![cached_card_id, fetched_card_id])
                .await
                .unwrap()
        }
    });

    for _ in 0..7 {
        let blocked_mixed_lookup =
            expect_blocked_lookup(&mut lookup_started_rx, &[fetched_card_id]).await;

        service.invalidate_all().await;

        let repopulate_cached_card = tokio::spawn({
            let service = service.clone();
            async move { service.check_cards(vec![cached_card_id]).await.unwrap() }
        });
        expect_blocked_lookup(&mut lookup_started_rx, &[cached_card_id])
            .await
            .notify_one();
        assert_live(&repopulate_cached_card.await.unwrap(), cached_card_id);

        blocked_mixed_lookup.notify_one();
    }

    let final_blocked_mixed_lookup =
        expect_blocked_lookup(&mut lookup_started_rx, &[fetched_card_id]).await;
    service.invalidate_all().await;

    let repopulate_cached_card = tokio::spawn({
        let service = service.clone();
        async move { service.check_cards(vec![cached_card_id]).await.unwrap() }
    });
    expect_blocked_lookup(&mut lookup_started_rx, &[cached_card_id])
        .await
        .notify_one();
    assert_live(&repopulate_cached_card.await.unwrap(), cached_card_id);

    let sleep_for =
        std::time::Duration::try_from(expires_at.duration_since(jiff::Timestamp::now()))
            .unwrap_or_default()
            + std::time::Duration::from_millis(25);
    tokio::time::sleep(sleep_for).await;
    final_blocked_mixed_lookup.notify_one();

    let states = mixed_lookup.await.unwrap();
    assert!(
        !matches!(states.get(&cached_card_id), Some(CardState::Live(_))),
        "expired cached live card was returned as live from the exhausted generation retry fallback: {states:?}"
    );
}

fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}
