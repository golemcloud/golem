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

use crate::Tracing;
use crate::durability::assert_snapshot_recovery_loaded;
use crate::instance_layer::{
    activation, initialize_entity, invoke_entity_method, middleware_activation,
    owner_component_metadata, run_synchronous_entity_invocation,
};
use crate::tool_discovery::deployment_state;
use async_trait::async_trait;

use golem_common::base_model::oplog::QueuedCardEvent;
use golem_common::model::agent::{AgentConfigEntryDto, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretReadMode, AgentSecretRevision, AgentSecretRevisionSelector,
    CanonicalAgentSecretPath,
};
use golem_common::model::card::{
    Card, CardId, CardManagedBy, CardManagedByRuntimeDerived, PolymorphicCard,
    PolymorphicPermissionPattern, StoredCard, parse_permission_fields,
    parse_polymorphic_permission,
};
use golem_common::model::component::{ComponentDto, ComponentId};
use golem_common::model::entity::{
    AgentEntity, ExecutableTarget, FilesystemCapability, ToolMiddlewareName,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::HostResponseSecretDisguised;
use golem_common::model::oplog::payload::types::SecretEgressError;
use golem_common::model::oplog::types::{SerializableP3SocketErrorCode, SerializableRpcError};
use golem_common::model::oplog::{
    HostRequest, HostRequestGolemRpcCreate, HostResponse, HostResponseFileSystemStat,
    HostResponseGolemRpcCreate, HostResponseKVUnit, HostResponseP3FileSystemStat,
    HostResponseP3FileSystemWriteAdmission, HostResponseP3SocketsTcpConnect,
    HostResponsePermissionCheck, OplogEntry, OplogIndex, PublicOplogEntry,
    PublicOplogEntryWithIndex, PublicQueuedCardEvent,
};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentId, AgentInvocationResult, AgentStatus, IdempotencyKey, OwnedAgentId, PendingCardEventRef,
    PromiseId,
};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::model::CardId as SchemaCardId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::components::rdb::docker_ignite::DockerIgniteRdb;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::card::{
    CardRevokeResult, CardService, CardState, RuntimeCardCreation,
};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::oplog::OplogOps;
use golem_worker_executor::workerctx::WorkerCtx;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, registry_test_card, start_with_overrides,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test_dep(scope = Shared)]
async fn permission_postgres() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await
}

#[test_dep(scope = Shared)]
async fn permission_mysql() -> DockerMysqlRdb {
    DockerMysqlRdb::new(&Uuid::new_v4().to_string()).await
}

#[test_dep(scope = Shared)]
async fn permission_ignite() -> DockerIgniteRdb {
    DockerIgniteRdb::new().await
}

/// The owner path of the test environment, as the test component service
/// names its account, application and environment.
const TEST_ENVIRONMENT_OWNER: &str = "test@golem/test-app/test-env";

fn scope_card_initial_permissions() -> Vec<PolymorphicPermissionPattern> {
    vec![
        parse_polymorphic_permission("card(*) @ * : derive : *").unwrap(),
        parse_polymorphic_permission("card(*) @ * : inspect : *").unwrap(),
    ]
}

fn p3_tcp_permission(port: u16) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("network() @ * : connect : 127.0.0.1:{port}"))
        .expect("valid test network permission")
}

fn filesystem_permission(verb: &str, path: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("filesystem(?agent) @ * : {verb} : {path}"))
        .expect("valid test filesystem permission")
}

fn secret_permission(verb: &str, path: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("secret(?env) @ * : {verb} : {path}"))
        .expect("valid test secret permission")
}

fn config_permission(path: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("config(?agent) @ * : read : {path}"))
        .expect("valid test config permission")
}

fn env_permission(name: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("env(?agent) @ * : read : {name}"))
        .expect("valid test environment permission")
}

fn kv_permission(verb: &str, store: &str, key: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("kv(?env) @ * : {verb} : {store}.{key}"))
        .expect("valid test key-value permission")
}

fn blob_permission(verb: &str, resource: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("blob(?env) @ * : {verb} : {resource}"))
        .expect("valid test blob permission")
}

fn normalized_error_contains(error: &str, expected: &str) -> bool {
    error
        .chars()
        .filter(|char| char.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
        .contains(expected)
}

fn is_not_permitted(error: &str) -> bool {
    normalized_error_contains(error, "notpermitted")
}

#[derive(Default)]
pub(crate) struct ScopeCardAuthority {
    revoked: AtomicBool,
    check_cards_count: AtomicUsize,
    create_card_count: AtomicUsize,
    revoke_card_count: AtomicUsize,
    root_card: RwLock<Option<StoredCard>>,
    additional_cards: RwLock<HashMap<CardId, StoredCard>>,
    /// Runtime cards that the registry no longer reports as live.
    revoked_cards: RwLock<HashSet<CardId>>,
    /// The number of `check_cards` calls naming a runtime card that answer before every runtime
    /// card is revoked externally.
    runtime_card_checks_before_revocation: std::sync::Mutex<Option<usize>>,
    create_card_gate: std::sync::Mutex<Option<CardServiceGate>>,
    revoke_card_gate: std::sync::Mutex<Option<CardServiceGate>>,
    /// The number of later `revoke_card` calls that revoke their card and then fail, as if the
    /// executor crashed after the revocation.
    failing_revocations: AtomicUsize,
    /// The number of later `create_runtime_card` calls that create their card and then fail, as
    /// if the executor crashed after the creation.
    failing_creations: AtomicUsize,
    record_revoked_cards_gate: std::sync::Mutex<Option<CardServiceGate>>,
    check_cards_gate: std::sync::Mutex<Option<CheckCardsGate>>,
    fail_gated_check_cards: AtomicBool,
}

/// Pauses the first `check_cards` call that names all of `card_ids`.
struct CheckCardsGate {
    card_ids: Vec<CardId>,
    gate: CardServiceGate,
}

/// Pauses one card service call until the test releases it.
struct CardServiceGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl CardServiceGate {
    fn install(slot: &std::sync::Mutex<Option<CardServiceGate>>) -> CardServiceGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *slot.lock().expect("card service gate lock poisoned") = Some(CardServiceGate {
            entered: entered_tx,
            release: release_rx,
        });
        CardServiceGateHandle {
            entered: Some(entered_rx),
            release: Some(release_tx),
        }
    }

    async fn pass(slot: &std::sync::Mutex<Option<CardServiceGate>>) {
        let gate = slot.lock().expect("card service gate lock poisoned").take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }
}

/// Dropping the handle releases the paused call.
struct CardServiceGateHandle {
    entered: Option<tokio::sync::oneshot::Receiver<()>>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

impl CardServiceGateHandle {
    async fn entered(&mut self) -> anyhow::Result<()> {
        let entered = self
            .entered
            .take()
            .ok_or_else(|| anyhow::anyhow!("card service gate was already entered"))?;
        tokio::time::timeout(Duration::from_secs(30), entered)
            .await
            .map_err(|_| anyhow::anyhow!("card service call did not reach its gate"))?
            .map_err(|_| anyhow::anyhow!("card service gate was dropped before it was entered"))
    }

    fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

impl ScopeCardAuthority {
    fn set_root_card(&self, card: StoredCard) {
        *self.root_card.write().expect("root-card lock poisoned") = Some(card);
    }

    fn root_card(&self) -> Option<StoredCard> {
        self.root_card
            .read()
            .expect("root-card lock poisoned")
            .clone()
    }

    fn root_card_id(&self) -> Option<CardId> {
        self.root_card().map(|card| card.card_id())
    }

    pub(crate) fn add_card(&self, card: StoredCard) {
        self.additional_cards
            .write()
            .expect("additional-card lock poisoned")
            .insert(card.card_id(), card);
    }

    fn card(&self, card_id: CardId) -> Option<StoredCard> {
        self.additional_cards
            .read()
            .expect("additional-card lock poisoned")
            .get(&card_id)
            .cloned()
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }

    fn is_revoked_card(&self, card_id: CardId) -> bool {
        self.revoked_cards
            .read()
            .expect("revoked-card lock poisoned")
            .contains(&card_id)
    }

    /// Revokes `card_id` and every runtime card derived from it, as the registry does, and
    /// returns the revoked cards.
    fn revoke_subtree(&self, card_id: CardId) -> Vec<CardId> {
        let cards = self
            .additional_cards
            .read()
            .expect("additional-card lock poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut revoked = self
            .revoked_cards
            .write()
            .expect("revoked-card lock poisoned");
        let mut subtree = vec![card_id];
        let mut index = 0;
        while index < subtree.len() {
            let parent = subtree[index];
            for child in cards
                .iter()
                .filter(|card| card.parent_ids().contains(&parent))
                .map(StoredCard::card_id)
            {
                if !subtree.contains(&child) {
                    subtree.push(child);
                }
            }
            index += 1;
        }
        subtree.retain(|card_id| revoked.insert(*card_id));
        subtree
    }

    /// Revokes every runtime card externally right after the `checks`-th later `check_cards` call
    /// that names a runtime card has answered.
    fn revoke_runtime_cards_after_checks(&self, checks: usize) {
        *self
            .runtime_card_checks_before_revocation
            .lock()
            .expect("revocation countdown lock poisoned") = Some(checks);
    }

    fn count_runtime_card_check(&self, card_ids: &[CardId]) {
        let names_runtime_card = {
            let cards = self
                .additional_cards
                .read()
                .expect("additional-card lock poisoned");
            card_ids.iter().any(|card_id| cards.contains_key(card_id))
        };
        if !names_runtime_card {
            return;
        }
        let revoke = {
            let mut remaining = self
                .runtime_card_checks_before_revocation
                .lock()
                .expect("revocation countdown lock poisoned");
            match remaining.as_mut() {
                Some(1) => {
                    *remaining = None;
                    true
                }
                Some(checks) => {
                    *checks -= 1;
                    false
                }
                None => false,
            }
        };
        if revoke {
            self.revoke_runtime_cards_externally();
        }
    }

    /// Revokes every runtime card outside the agent's wallets, without notifying any holder.
    fn revoke_runtime_cards_externally(&self) {
        let card_ids = self
            .additional_cards
            .read()
            .expect("additional-card lock poisoned")
            .keys()
            .copied()
            .collect::<Vec<_>>();
        self.revoked_cards
            .write()
            .expect("revoked-card lock poisoned")
            .extend(card_ids);
    }

    fn reset_check_cards_count(&self) {
        self.check_cards_count.store(0, Ordering::SeqCst);
    }

    fn check_cards_count(&self) -> usize {
        self.check_cards_count.load(Ordering::SeqCst)
    }

    fn revoke_card_count(&self) -> usize {
        self.revoke_card_count.load(Ordering::SeqCst)
    }

    fn gate_revoke_card(&self) -> CardServiceGateHandle {
        CardServiceGate::install(&self.revoke_card_gate)
    }

    fn gate_create_card(&self) -> CardServiceGateHandle {
        CardServiceGate::install(&self.create_card_gate)
    }

    fn gate_record_revoked_cards(&self) -> CardServiceGateHandle {
        CardServiceGate::install(&self.record_revoked_cards_gate)
    }

    fn gate_check_cards(&self, card_ids: Vec<CardId>) -> CardServiceGateHandle {
        let slot = std::sync::Mutex::new(None);
        let handle = CardServiceGate::install(&slot);
        let gate = slot
            .into_inner()
            .expect("card service gate lock poisoned")
            .expect("card service gate was just installed");
        *self
            .check_cards_gate
            .lock()
            .expect("check-cards gate lock poisoned") = Some(CheckCardsGate { card_ids, gate });
        handle
    }

    /// Fails the `check_cards` call that the installed gate pauses once the test releases it.
    fn fail_gated_check_cards(&self) {
        self.fail_gated_check_cards.store(true, Ordering::SeqCst);
    }

    /// Returns whether the installed gate paused this call.
    async fn pass_check_cards_gate(&self, card_ids: &[CardId]) -> bool {
        let gate = {
            let mut slot = self
                .check_cards_gate
                .lock()
                .expect("check-cards gate lock poisoned");
            if slot
                .as_ref()
                .is_some_and(|gate| gate.card_ids.iter().all(|id| card_ids.contains(id)))
            {
                slot.take().map(|gate| gate.gate)
            } else {
                None
            }
        };
        let Some(gate) = gate else {
            return false;
        };
        let _ = gate.entered.send(());
        let _ = gate.release.await;
        true
    }
}

pub(crate) struct ScopeCardService {
    pub(crate) authority: Arc<ScopeCardAuthority>,
}

fn card_is_expired(card: &StoredCard) -> bool {
    card.expires_at()
        .is_some_and(|expires_at| expires_at <= jiff::Timestamp::now())
}

/// Decrements `counter` if it is positive, and returns whether it was.
fn take_one(counter: &AtomicUsize) -> bool {
    counter
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
}

#[async_trait]
impl CardService for ScopeCardService {
    async fn record_revoked_cards(&self, card_ids: &[CardId]) {
        CardServiceGate::pass(&self.authority.record_revoked_cards_gate).await;
        if self
            .authority
            .root_card_id()
            .is_some_and(|root_card_id| card_ids.contains(&root_card_id))
        {
            self.authority.revoke();
        }
    }

    async fn create_runtime_card(
        &self,
        mut card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        self.authority
            .create_card_count
            .fetch_add(1, Ordering::SeqCst);
        CardServiceGate::pass(&self.authority.create_card_gate).await;
        // As the registry does, a revoked runtime card is never created again, and a revoked or
        // expired parent refuses its child.
        if self.authority.is_revoked_card(card.card_id()) {
            return Ok(RuntimeCardCreation::Revoked);
        }
        if let Some(parent_id) = card.parent_ids().iter().find(|parent_id| {
            self.authority.is_revoked_card(**parent_id)
                || self
                    .authority
                    .card(**parent_id)
                    .is_some_and(|parent| card_is_expired(&parent))
        }) {
            return Err(WorkerExecutorError::runtime(format!(
                "Failed creating runtime permission card: parent card {parent_id} not found"
            )));
        }
        if let StoredCard::Concrete(card) = &mut card {
            card.managed_by = Some(CardManagedBy::RuntimeDerived(provenance));
        }
        self.authority.add_card(card.clone());
        if take_one(&self.authority.failing_creations) {
            return Err(WorkerExecutorError::runtime(
                "injected failure after the runtime card was created",
            ));
        }
        Ok(RuntimeCardCreation::Created(Box::new(card)))
    }

    async fn revoke_card(&self, card_id: CardId) -> Result<CardRevokeResult, WorkerExecutorError> {
        self.authority
            .revoke_card_count
            .fetch_add(1, Ordering::SeqCst);
        CardServiceGate::pass(&self.authority.revoke_card_gate).await;
        let revoked = self.authority.revoke_subtree(card_id);
        if take_one(&self.authority.failing_revocations) {
            return Err(WorkerExecutorError::runtime(
                "injected failure after the card was revoked",
            ));
        }
        Ok(CardRevokeResult::Revoked(revoked))
    }

    async fn live_ancestor_ids_including_self(
        &self,
        card: &StoredCard,
    ) -> Result<Vec<CardId>, WorkerExecutorError> {
        Ok(std::iter::once(card.card_id())
            .chain(card.parent_ids().iter().copied())
            .collect())
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        self.authority
            .check_cards_count
            .fetch_add(1, Ordering::SeqCst);
        if self.authority.pass_check_cards_gate(&card_ids).await
            && self
                .authority
                .fail_gated_check_cards
                .swap(false, Ordering::SeqCst)
        {
            return Err(WorkerExecutorError::runtime(
                "injected card service failure",
            ));
        }
        let root_card = self.authority.root_card().ok_or_else(|| {
            WorkerExecutorError::runtime("scope-card test root was not configured")
        })?;
        let root_card_id = root_card.card_id();
        let root_is_revoked = self.authority.revoked.load(Ordering::SeqCst);
        let states = card_ids
            .iter()
            .copied()
            .map(|card_id| {
                let state = if card_id == root_card_id {
                    if root_is_revoked {
                        CardState::Revoked
                    } else {
                        CardState::Live(Box::new(root_card.clone()))
                    }
                } else if self.authority.is_revoked_card(card_id) {
                    CardState::Revoked
                } else if let Some(card) = self.authority.card(card_id) {
                    // As the card service does, an expired card is reported as revoked.
                    if card_is_expired(&card) {
                        CardState::Revoked
                    } else {
                        CardState::Live(Box::new(card))
                    }
                } else {
                    CardState::Unknown
                };
                (card_id, state)
            })
            .collect();
        self.authority.count_runtime_card_check(&card_ids);
        Ok(states)
    }
}

async fn start_scope_card_executor(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    authority: Arc<ScopeCardAuthority>,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new(move || {
                Arc::new(ScopeCardService {
                    authority: authority.clone(),
                })
            })),
            ..TestExecutorOverrides::agent_sockets_enabled()
        },
    )
    .await
}

pub(crate) fn configure_scope_card_root(
    authority: &ScopeCardAuthority,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<CardId> {
    let card = component
        .metadata
        .agent_type_provision_configs
        .get(&agent_id.agent_type)
        .map(|config| &config.initial_permissions)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing scope-card test initial card"))?;
    let card = StoredCard::Polymorphic(card);
    let card_id = card.card_id();
    authority.set_root_card(card);
    Ok(card_id)
}

async fn assert_scope_absent(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    target: &golem_common::model::agent::ParsedAgentKey,
    scope_card_id: SchemaCardId,
) -> anyhow::Result<()> {
    let present = executor
        .invoke_and_await_agent(component, target, "has_card", data_value!(scope_card_id))
        .await?
        .into_typed::<bool>()?;
    assert!(!present, "scope card must not survive invocation end");
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_cards_are_delivered_by_both_await_variants_and_removed_at_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "await-caller");
    let target_name = "await-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let (present, parent_matches, inspect_matches, scope_card_id) = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "invoke_and_await_scope",
            data_value!(target_name),
        )
        .await?
        .into_typed::<(bool, bool, bool, SchemaCardId)>()?;
    assert_eq!(
        (present, parent_matches, inspect_matches),
        (true, true, true)
    );
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;

    let (present, parent_matches, inspect_matches, scope_card_id) = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "async_invoke_and_await_scope",
            data_value!(target_name),
        )
        .await?
        .into_typed::<(bool, bool, bool, SchemaCardId)>()?;
    assert_eq!(
        (present, parent_matches, inspect_matches),
        (true, true, true)
    );
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;

    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// The export's return cuts off the lent scope card: a call the callee makes before it returns
/// lists the card, and background work that runs right after `task.return` no longer does. The
/// recorded history replays after a real executor restart, and a new invocation on the
/// reconstructed agent is cut off the same way.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn lent_scope_card_is_cut_off_at_the_callee_export_return_live_and_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "return-cut-off-caller");
    let target_name = "return-cut-off-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let before_return = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_scope_around_return",
            data_value!(target_name),
        )
        .await?
        .into_typed::<Option<SchemaCardId>>()?;
    assert!(
        before_return.is_some(),
        "a call made before the export returned must list the lent scope card"
    );
    let after_return = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<Option<SchemaCardId>>>()?;
    assert_eq!(
        after_return,
        vec![None],
        "background work after the export returned must not list the lent scope card"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;

    let replayed = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<Option<SchemaCardId>>>()?;
    assert_eq!(
        replayed,
        vec![None],
        "replay reproduces the recorded cut-off"
    );

    let before_return = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_scope_around_return",
            data_value!(target_name),
        )
        .await?
        .into_typed::<Option<SchemaCardId>>()?;
    assert!(
        before_return.is_some(),
        "after the restart, a call made before the export returned must list the lent scope card"
    );
    let after_return = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<Option<SchemaCardId>>>()?;
    assert_eq!(
        after_return,
        vec![None, None],
        "after the restart, background work after the export returned must not list the lent \
         scope card"
    );

    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// After the export's return, background work can neither lend the lent scope card through a
/// handle it obtained before the return, nor lend a card derived from it, nor derive from it. A
/// scope card derived from the callee's own wallet stays usable. The checks replay after a real
/// executor restart and hold again for a new invocation on the reconstructed agent.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn lent_scope_card_handles_are_refused_after_the_callee_export_return_live_and_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "handle-cut-off-caller");
    let target_name = "handle-cut-off-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let witness_name = "handle-cut-off-witness";
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let lend = async |executor: &TestWorkerExecutor| -> anyhow::Result<Vec<(String, bool)>> {
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "lend_scope_for_handle_use",
                data_value!(target_name, witness_name),
            )
            .await?
            .into_typed::<Vec<(String, bool)>>()
    };
    let checks_after_return =
        async |executor: &TestWorkerExecutor| -> anyhow::Result<Vec<Vec<(String, bool)>>> {
            executor
                .invoke_and_await_agent(
                    &component,
                    &target,
                    "lent_scope_handle_checks_after_return",
                    data_value!(),
                )
                .await?
                .into_typed::<Vec<Vec<(String, bool)>>>()
        };
    let assert_all_hold = |checks: &[(String, bool)], when: &str| {
        let failed = checks
            .iter()
            .filter(|(_, holds)| !holds)
            .map(|(check, _)| check.as_str())
            .collect::<Vec<_>>();
        assert!(!checks.is_empty(), "{when}: no checks were made");
        assert!(failed.is_empty(), "{when}: failed checks: {failed:?}");
    };

    assert_all_hold(&lend(&executor).await?, "before the return");
    let after_return = checks_after_return(&executor).await?;
    assert_eq!(after_return.len(), 1);
    assert_all_hold(&after_return[0], "after the return");

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;

    let replayed = checks_after_return(&executor).await?;
    assert_eq!(
        replayed, after_return,
        "replay reproduces the recorded checks"
    );

    assert_all_hold(
        &lend(&executor).await?,
        "before the return, after the restart",
    );
    let after_return = checks_after_return(&executor).await?;
    assert_eq!(after_return.len(), 2);
    assert_all_hold(&after_return[1], "after the return, after the restart");

    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// The checks that `SharedScopeAgent::scope_checks` returns: the holder's, each other
/// invocation's, and those of the holder's background work after its return.
type SharedScopeChecks = (
    Vec<(String, bool)>,
    Vec<Vec<(String, bool)>>,
    Vec<(String, bool)>,
);

/// The card gate on an agent that is not serial: invocation A keeps the handle of the scope card
/// lent to it in the shared agent value. A can use it before and after an await and in its
/// background work until its return. Invocation B, which runs while A waits, is refused through
/// the same handle, and so is every invocation after A's return and A's own background work after
/// it. A real executor restart while A waits replays the same decisions, and a restart after the
/// end replays them again.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_lent_scope_card_is_refused_to_other_invocations_of_a_non_serial_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .update_agent_provision_config("SharedScopeAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "card-gate-caller");
    let witness_name = "card-gate-witness";
    let witness = agent_key!("ScopeCardAgent", witness_name);
    let target_name = "card-gate-target";
    let target = agent_key!("SharedScopeAgent", target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, witness.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let invoke_target = async |executor: &TestWorkerExecutor,
                               method: &str,
                               params: golem_common::schema::TypedSchemaValue|
           -> anyhow::Result<golem_test_framework::dsl::AgentResult> {
        executor
            .invoke_and_await_agent(&component, &target, method, params)
            .await
    };
    let use_held_scope = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let checks = invoke_target(executor, "use_held_scope", data_value!(witness_name))
            .await?
            .into_typed::<Vec<(String, bool)>>()?;
        assert!(
            checks.iter().all(|(_, holds)| *holds),
            "another invocation used the held card: {checks:?}"
        );
        Ok(())
    };
    let scope_checks = async |executor: &TestWorkerExecutor| -> anyhow::Result<SharedScopeChecks> {
        invoke_target(executor, "scope_checks", data_value!())
            .await?
            .into_typed::<SharedScopeChecks>()
    };
    const POLL_TIMEOUT: Duration = Duration::from_secs(20);
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    let release = invoke_target(&executor, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    executor
        .invoke_agent(
            &component,
            &caller,
            "lend_scope_to_shared",
            data_value!(target_name, witness_name, release.clone()),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + POLL_TIMEOUT;
    while !invoke_target(&executor, "holds_lent_scope", data_value!())
        .await?
        .into_typed::<bool>()?
    {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the shared agent never received the lent card"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    use_held_scope(&executor).await?;

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    use_held_scope(&executor).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let deadline = tokio::time::Instant::now() + POLL_TIMEOUT;
    let checks = loop {
        let checks = scope_checks(&executor).await?;
        if !checks.2.is_empty() {
            break checks;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the holder's background work never ran after its return: {checks:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    use_held_scope(&executor).await?;

    let (holder, _, after_return) = &checks;
    assert_eq!(
        holder
            .iter()
            .map(|(check, _)| check.as_str())
            .collect::<Vec<_>>(),
        vec![
            "lending the lent card before an await is permitted",
            "lending the lent card after an await is permitted",
            "lending the lent card in background work before the return is permitted",
        ]
    );
    assert!(
        holder.iter().all(|(_, holds)| *holds),
        "the holder could not use its lent card before its return: {holder:?}"
    );
    assert!(
        after_return.iter().all(|(_, holds)| *holds),
        "the holder's background work used the lent card after the return: {after_return:?}"
    );
    let checks = scope_checks(&executor).await?;
    assert_eq!(checks.1.len(), 3, "each use of the held card is recorded");

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        scope_checks(&executor).await?,
        checks,
        "replay reproduces the recorded decisions"
    );
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// A crash during the drain, while the export's return hides the lent scope card, must not drop
/// the roots of the still-installed card. The lent card has a root that expires. After a real
/// executor restart, replay reaches its tail in background work that runs after the cut-off,
/// before the root expires. The background work then stays resident in a synchronous call until
/// the root expired, and makes a card call. Only the roots that the replay finish kept let that
/// card call's boundary revoke the expired root.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn hidden_scope_card_roots_survive_replay_finished_during_the_drain(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "drain-roots-caller");
    let target_name = "drain-roots-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let witness_name = "drain-roots-witness";
    let witness = agent_key!("ScopeCardAgent", witness_name);
    let root_card = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let witness_worker = executor.start_agent(&component.id, witness.clone()).await?;

    // Whole seconds, so the expiry survives any timestamp encoding unchanged.
    let now = jiff::Timestamp::from_second(jiff::Timestamp::now().as_second())
        .expect("the current time is a valid timestamp");
    let root_expiry = now + jiff::SignedDuration::from_secs(40);
    let expiring_root = concrete_inspect_card(root_card, Some(root_expiry));
    let expiring_root_id = expiring_root.card_id();
    authority.add_card(expiring_root.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, expiring_root)
        .await?;

    let witness_release = executor
        .invoke_and_await_agent(
            &component,
            &witness,
            "create_release_promise",
            data_value!(),
        )
        .await?
        .into_typed::<PromiseId>()?;
    let release = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_scope_held_through_drain",
            data_value!(
                target_name,
                witness_name,
                witness_release.clone(),
                (
                    root_expiry.as_second(),
                    root_expiry.subsec_nanosecond() as u32
                )
            ),
        )
        .await?
        .into_typed::<PromiseId>()?;
    executor
        .wait_for_status(
            &target_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    // The witness suspends only after the callee's replay finished and its
    // background work called `await_release`.
    executor
        .wait_for_status(
            &witness_worker,
            AgentStatus::Suspended,
            Duration::from_secs(15),
        )
        .await?;
    let until_expiry = Duration::try_from(root_expiry - jiff::Timestamp::now()).map_err(|_| {
        anyhow::anyhow!("the root expired before the callee's replay finished; the test cannot run")
    })?;
    tokio::time::sleep(until_expiry + Duration::from_secs(1)).await;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &witness_release,
            vec![1],
        )
        .await?;
    // Queued behind the drain, so it runs after the drain ended.
    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?;

    let target_oplog = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        target_oplog.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::CardRevokedCascade(params)
                if params.revoked_card_ids.contains(&expiring_root_id)
        )),
        "the callee must revoke the expired root of the hidden scope card"
    );
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn lent_scope_card_is_listed_only_to_a_callee_that_may_inspect_cards(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let lent_env = vec![("LENT_ENV".to_string(), "lent".to_string())];
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("SealedScopeAgent")
        .with_env("SealedScopeAgent", lent_env.clone())
        .with_env("ScopeCardAgent", lent_env)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.extend(scope_card_initial_permissions());
            grants.push(
                parse_polymorphic_permission("env(?env/*/*) @ * : read : LENT_ENV")
                    .expect("valid lent environment permission"),
            );
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "lent-env-caller");
    let sealed_target_name = "sealed-target";
    let sealed_target = agent_key!("SealedScopeAgent", sealed_target_name);
    let inspecting_target_name = "inspecting-target";
    let inspecting_target = agent_key!("ScopeCardAgent", inspecting_target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let sealed_worker = executor
        .start_agent(&component.id, sealed_target.clone())
        .await?;

    // Without card:inspect the lent scope card stays out of the wallet listing,
    // but its grant still lets the callee read the variable during the call.
    let (listed, value, slot_grant_is_invalid, root_card_id) = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_env_scope",
            data_value!(sealed_target_name, true, TEST_ENVIRONMENT_OWNER),
        )
        .await?
        .into_typed::<(Option<SchemaCardId>, Option<String>, bool, SchemaCardId)>()?;
    assert!(listed.is_none(), "a sealed scope card must not be listed");
    assert_eq!(value.as_deref(), Some("lent"));
    assert!(
        slot_grant_is_invalid,
        "a requested grant with an owner slot must be an invalid pattern"
    );

    // The callee itself has no grant for the variable.
    let (listed, value) = executor
        .invoke_and_await_agent(
            &component,
            &sealed_target,
            "lent_scope_observation",
            data_value!(root_card_id),
        )
        .await?
        .into_typed::<(Option<SchemaCardId>, Option<String>)>()?;
    assert_eq!((listed, value), (None, None));

    let (listed, _, _, _) = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_env_scope",
            data_value!(inspecting_target_name, false, TEST_ENVIRONMENT_OWNER),
        )
        .await?
        .into_typed::<(Option<SchemaCardId>, Option<String>, bool, SchemaCardId)>()?;
    let scope_card_id = listed.expect("a callee with card:inspect must see the lent scope card");
    assert_scope_absent(&executor, &component, &inspecting_target, scope_card_id).await?;

    executor.check_oplog_is_queryable(&sealed_worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_card_revoked_at_the_wallet_boundary_is_not_listed_to_an_inspecting_callee(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "revoked-lent-caller");
    let target_name = "revoked-lent-target";
    let target = agent_key!("SealedScopeAgent", target_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    // The callee may inspect cards through its own card, which the revocation
    // of the scope card's root does not touch.
    let target_card = StoredCard::Polymorphic(
        component
            .metadata
            .agent_type_provision_configs
            .get(&target.agent_type)
            .map(|config| &config.initial_permissions)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing sealed-scope test initial card"))?,
    );
    let target_card_id = target_card.card_id();
    authority.add_card(target_card);
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;

    // Pause the callee's self-wallet call while its wallet snapshot holds the
    // card-event boundary, and queue the revocation of the scope card's root
    // behind it. The revocation is then applied by the authority boundary that
    // self-wallet crosses before it lists the lent scope card.
    let mut gate = authority.gate_check_cards(vec![target_card_id, root_card_id]);
    let key = IdempotencyKey::fresh();
    let params = data_value!(target_name);
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "lend_scope_to_observer",
            params.clone(),
        )
        .await?;
    gate.entered().await?;
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        gate.release();
    };
    let (queued, ()) = tokio::join!(
        executor.queue_card_revocation(&target_worker.agent_id, root_card_id),
        release
    );
    queued?;

    let (listed, parent_refused) = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "lend_scope_to_observer",
            params,
        )
        .await?
        .into_typed::<(bool, bool)>()?;
    assert!(
        !listed,
        "a scope card revoked at the wallet boundary must not be listed"
    );
    assert!(
        parent_refused,
        "a revoked scope card must not be usable as a scope parent"
    );
    Ok(())
}

/// The wallet observation that the guest makes in each read of a `remember_wallet_*` call.
#[derive(Clone, Copy, Debug)]
enum WalletRead {
    /// `self-wallet`, kept as the number of listed cards.
    CardCount,
    /// `self-version`, kept as the wallet generation.
    Generation,
}

impl WalletRead {
    fn method(self) -> &'static str {
        match self {
            WalletRead::CardCount => "remember_wallet_card_counts",
            WalletRead::Generation => "remember_wallet_generations",
        }
    }

    fn host_function(self) -> HostFunctionName {
        match self {
            WalletRead::CardCount => HostFunctionName::GolemPermissionsSelfWallet,
            WalletRead::Generation => HostFunctionName::GolemPermissionsSelfVersion,
        }
    }
}

/// How the card service call that the gate pauses inside a wallet read ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PausedRead {
    /// The read lists the wallet it observed.
    Completes,
    /// The read fails, so its invocation traps and is retried by reconstruction.
    Fails,
}

/// The oplog indices of the wallet reads of `read` in the invocation that `key` started: the
/// `Start` of each read in guest order, its `End`, and the invocation's `AgentInvocationStarted`
/// and `AgentInvocationFinished`.
struct RecordedWalletReads {
    started: OplogIndex,
    finished: Option<OplogIndex>,
    reads: Vec<(OplogIndex, Option<OplogIndex>)>,
}

impl RecordedWalletReads {
    fn find(
        entries: &std::collections::BTreeMap<OplogIndex, OplogEntry>,
        key: &golem_common::model::InvocationId,
        read: WalletRead,
    ) -> Option<Self> {
        let started = entries.iter().find_map(|(index, entry)| {
            matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if idempotency_key == key
            )
            .then_some(*index)
        })?;
        let finished = entries.range(started.next()..).find_map(|(index, entry)| {
            matches!(entry, OplogEntry::AgentInvocationFinished { .. }).then_some(*index)
        });
        let after_start = entries.range(started.next()..);
        let reads = after_start
            .clone()
            .filter(|(index, _)| finished.is_none_or(|finished| **index < finished))
            .filter_map(|(index, entry)| match entry {
                OplogEntry::Start { function_name, .. }
                    if *function_name == read.host_function() =>
                {
                    let end = after_start.clone().find_map(|(end_index, entry)| {
                        matches!(entry,
                            OplogEntry::End { start_index, .. } if start_index == index
                        )
                        .then_some(*end_index)
                    });
                    Some((*index, end))
                }
                _ => None,
            })
            .collect();
        Some(Self {
            started,
            finished,
            reads,
        })
    }

    fn completed_reads(&self) -> usize {
        self.reads.iter().filter(|(_, end)| end.is_some()).count()
    }
}

async fn read_whole_oplog(
    owner: &golem_worker_executor::services::active_agents::ActiveAgent<
        golem_worker_executor_test_utils::TestWorkerCtx,
    >,
) -> std::collections::BTreeMap<OplogIndex, OplogEntry> {
    let oplog = owner.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    oplog
        .read_exact(OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap()
}

/// Makes `reads` adjacent wallet reads of `read` in one invocation and revokes one of the two
/// wallet cards while read `paused_read` (1-based) holds the card-event boundary. The revocation
/// waits on the boundary's fair mutex before the paused read continues, so it applies at the
/// boundary of the next read: no sleep or runtime hook places it. Then the executor is dropped
/// and a new executor over the same storage reconstructs the agent, which must keep the
/// observations of the live run.
///
/// When `paused` is [`PausedRead::Fails`], the paused read fails after its `Start` is committed.
/// The retry reconstructs the agent, replays the completed reads from their records and completes
/// the incomplete read live, so that read and the later ones observe the revocation.
async fn wallet_reads_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
    read: WalletRead,
    reads: u32,
    paused_read: usize,
    paused: PausedRead,
) -> anyhow::Result<()> {
    use golem_common::model::OwnedAgentId;

    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", agent_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    let extra = registry_test_card();
    let extra_id = extra.card_id();
    authority.add_card(extra.clone());
    executor.queue_card_install(&worker.agent_id, extra).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );

    let unchanged = executor
        .invoke_and_await_agent(&component, &caller, read.method(), data_value!(reads))
        .await?
        .into_typed::<Vec<u64>>()?;
    assert_eq!(unchanged.len(), reads as usize);
    assert!(
        unchanged.iter().all(|observed| *observed == unchanged[0]),
        "reads of an unchanged wallet must agree: {unchanged:?}"
    );
    if matches!(read, WalletRead::CardCount) {
        assert_eq!(unchanged[0], 2);
    }
    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "remembered_wallet_observations",
                data_value!()
            )
            .await?
            .into_typed::<Vec<u64>>()?,
        unchanged,
        "the unchanged-wallet reconstruction control must keep every observation"
    );

    let owner = executor
        .active_agent(&OwnedAgentId::new(
            context.default_environment_id,
            &worker.agent_id,
        ))
        .await
        .ok_or_else(|| anyhow::anyhow!("the reconstructed agent is not active"))?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker.agent_id, &key, read.method())
        .await?;
    let wallet_ids = vec![root_card_id, extra_id];
    let mut gate = authority.gate_check_cards(wallet_ids.clone());
    let live_call = executor.invoke_and_await_agent_with_key(
        &component,
        &caller,
        &key,
        read.method(),
        data_value!(reads),
    );
    let revoke_during_read = async {
        let mut in_paused_read = false;
        for _ in 0..64 {
            gate.entered().await?;
            let entries = read_whole_oplog(&owner).await;
            in_paused_read = RecordedWalletReads::find(&entries, &stored_key, read)
                .is_some_and(|recorded| recorded.completed_reads() == paused_read - 1);
            if in_paused_read {
                break;
            }
            let next = authority.gate_check_cards(wallet_ids.clone());
            gate.release();
            gate = next;
        }
        assert!(
            in_paused_read,
            "the gate must pause wallet read {paused_read} of the guest invocation"
        );
        if paused == PausedRead::Fails {
            authority.fail_gated_check_cards();
        }
        // Register the revocation's waiter while the paused read still holds the boundary. The
        // fair mutex hands it the boundary before the guest's next wallet read.
        let primary = owner.primary();
        let card_ids = [extra_id];
        let revoke = primary.queue_card_revocations(&card_ids);
        tokio::pin!(revoke);
        assert!(futures::poll!(&mut revoke).is_pending());
        gate.release();
        revoke.await?;
        Ok::<_, anyhow::Error>(())
    };
    let (live, ()) = tokio::try_join!(live_call, revoke_during_read)?;
    let live = live.into_typed::<Vec<u64>>()?;

    let first_changed = match paused {
        PausedRead::Completes => paused_read,
        PausedRead::Fails => paused_read - 1,
    };
    assert_eq!(live.len(), reads as usize);
    assert_eq!(
        live[..first_changed],
        unchanged[..first_changed],
        "reads before the revocation must observe the unchanged wallet: {live:?}"
    );
    assert!(
        live[first_changed..]
            .iter()
            .all(|observed| *observed == live[first_changed]),
        "reads after the revocation must agree: {live:?}"
    );
    match read {
        WalletRead::CardCount => assert_eq!(live[first_changed], 1, "{live:?}"),
        WalletRead::Generation => assert!(live[first_changed] > unchanged[0], "{live:?}"),
    }

    let entries = read_whole_oplog(&owner).await;
    drop(owner);
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority).await?;
    let reconstructed = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "remembered_wallet_observations",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<u64>>()?;
    assert_eq!(
        reconstructed, live,
        "reconstruction must keep the guest's observations"
    );

    let recorded = RecordedWalletReads::find(&entries, &stored_key, read)
        .ok_or_else(|| anyhow::anyhow!("the invocation was not started"))?;
    let finished = recorded
        .finished
        .ok_or_else(|| anyhow::anyhow!("the invocation did not finish"))?;
    assert!(
        entries
            .range(recorded.started.next()..finished)
            .all(|(_, entry)| match entry {
                OplogEntry::Start { function_name, .. } => *function_name == read.host_function(),
                _ => true,
            }),
        "no other host call may separate the wallet reads"
    );
    assert_eq!(
        recorded.reads.len(),
        reads as usize,
        "each read must have exactly one recorded call, also the repaired one"
    );
    let ends = recorded
        .reads
        .iter()
        .map(|(_, end)| end.ok_or_else(|| anyhow::anyhow!("a wallet read has no End")))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let cascade = entries
        .range(recorded.started.next()..finished)
        .find_map(|(index, entry)| match entry {
            OplogEntry::CardRevokedCascade {
                revoked_card_ids, ..
            } if revoked_card_ids.contains(&extra_id) => Some(*index),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("the revocation was not applied in the invocation"))?;
    // The paused read's next boundary applies the revocation: in a completing `self-wallet` read
    // that is the boundary that decides the lent scope card, after the read listed its cards.
    let after = recorded.reads[paused_read - 1].0;
    let before = match paused {
        PausedRead::Completes => ends[paused_read],
        PausedRead::Fails => ends[paused_read - 1],
    };
    assert!(
        after < cascade && cascade < before,
        "the revocation {cascade} must be recorded between {after} and {before}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn adjacent_wallet_reads_keep_their_observations_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    wallet_reads_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "adjacent-wallet-reads",
        WalletRead::CardCount,
        2,
        1,
        PausedRead::Completes,
    )
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_revocation_after_a_later_wallet_read_keeps_every_observation_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    wallet_reads_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "later-wallet-read",
        WalletRead::CardCount,
        4,
        3,
        PausedRead::Completes,
    )
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn adjacent_wallet_version_reads_keep_their_generations_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    wallet_reads_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "adjacent-wallet-versions",
        WalletRead::Generation,
        3,
        2,
        PausedRead::Completes,
    )
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn an_incomplete_wallet_read_observes_the_live_wallet_when_repaired(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    wallet_reads_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "incomplete-wallet-read",
        WalletRead::CardCount,
        3,
        2,
        PausedRead::Fails,
    )
    .await
}

/// A card operation whose authorization decision `card_decisions_survive_reconstruction` makes
/// twice, and the card event that changes the decision between the two calls.
#[derive(Clone, Copy, Debug)]
enum CardDecision {
    /// `derive-scope` from a scope card; the root card is revoked.
    DeriveScope,
    /// `inspect-card` without `card:inspect`; a card that grants it is installed.
    InspectCard,
    /// `derive` without `card:derive`; a card that grants it is installed.
    Derive,
    /// `derive-from-wallet` of `card:inspect` and `card:derive` with only `card:derive`; a card
    /// that grants `card:inspect` is installed, so no single wallet card covers the request.
    DeriveFromWallet,
    /// `install-card` without `card:install` of a card whose recipient excludes the target; a
    /// card that grants `card:install` is installed, so the second install reaches the recipient
    /// check instead of the transfer. Each call inspects its card first, so the second call
    /// applies the card event before its install records anything.
    InstallCard,
}

impl CardDecision {
    fn operation(self) -> &'static str {
        match self {
            CardDecision::DeriveScope => "derive-scope",
            CardDecision::InspectCard => "inspect-card",
            CardDecision::Derive => "derive",
            CardDecision::DeriveFromWallet => "derive-from-wallet",
            CardDecision::InstallCard => "install-card",
        }
    }

    fn host_function(self) -> HostFunctionName {
        match self {
            CardDecision::DeriveScope => HostFunctionName::GolemPermissionsDeriveScopeDecision,
            CardDecision::InspectCard => HostFunctionName::GolemPermissionsInspectDecision,
            CardDecision::Derive => HostFunctionName::GolemPermissionsDeriveDecision,
            CardDecision::DeriveFromWallet => {
                HostFunctionName::GolemPermissionsDeriveFromWalletDecision
            }
            CardDecision::InstallCard => HostFunctionName::GolemPermissionsInstallDecision,
        }
    }

    /// The `card` verbs that the caller's initial card grants.
    fn initial_card_verbs(self) -> &'static [&'static str] {
        match self {
            CardDecision::DeriveScope | CardDecision::InstallCard => &["derive", "inspect"],
            CardDecision::InspectCard | CardDecision::Derive => &[],
            CardDecision::DeriveFromWallet => &["derive"],
        }
    }

    /// The `card` verb that the card installed between the two calls grants, or `None` when the
    /// initial card is revoked instead.
    fn installed_card_verb(self) -> Option<&'static str> {
        match self {
            CardDecision::DeriveScope => None,
            CardDecision::InspectCard | CardDecision::DeriveFromWallet => Some("inspect"),
            CardDecision::Derive => Some("derive"),
            CardDecision::InstallCard => Some("install"),
        }
    }

    /// The outcomes of the two calls in the live run.
    fn live_outcomes(self) -> [&'static str; 2] {
        match self {
            CardDecision::DeriveScope => ["ok", "not-permitted"],
            CardDecision::InspectCard | CardDecision::Derive => ["not-permitted", "ok"],
            CardDecision::DeriveFromWallet => {
                ["lower-bound-too-broad", "wallet-multi-source-required"]
            }
            CardDecision::InstallCard => ["not-permitted", "install-recipient-mismatch"],
        }
    }
}

/// The message that the host-api-tests agent logs between the two calls of
/// `remember_card_decisions_around_gap`.
const CARD_DECISION_GAP_MARKER: &str = "card-decision-gap";

fn is_card_decision_gap_marker(entry: &OplogEntry) -> bool {
    matches!(entry, OplogEntry::Log { message, .. } if message == CARD_DECISION_GAP_MARKER)
}

/// A concrete card derived from `parent` that grants `card:<verb>`.
fn concrete_card_granting(parent: CardId, verb: &str) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: vec![parent],
        lower_positive: vec![
            parse_permission_fields("card", "*", "*", verb, "*").expect("valid card grant"),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

/// Makes `decision`'s operation twice in one invocation and changes the caller's wallet between
/// the two calls, where no recorded entry separates them: the agent logs a marker, which is a
/// hint, and the test queues the card event while a gate holds the guest in the marker's append.
/// The live run applies the event at the second call only, so the two calls return different
/// outcomes. Then a new executor reconstructs the agent, which must keep both outcomes: replay
/// commits the entry before the first call and publishes every card event up to the next
/// recorded entry, so a first decision that records nothing would observe the event. Each
/// recorded decision names the invocation that made it, and replay accepts it for that invocation.
async fn card_decisions_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
    decision: CardDecision,
) -> anyhow::Result<()> {
    use golem_common::model::OwnedAgentId;

    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.retain(|pattern| !matches!(pattern, PolymorphicPermissionPattern::Card(_)));
            positive.extend(decision.initial_card_verbs().iter().map(|verb| {
                parse_polymorphic_permission(&format!("card(*) @ * : {verb} : *")).unwrap()
            }));
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", agent_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target = agent_key!("ScopeCardAgent", format!("{agent_name}-target"));
    // An installation reaches only an existing agent, so the target exists before the call.
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let owner = executor
        .active_agent(&OwnedAgentId::new(
            context.default_environment_id,
            &worker.agent_id,
        ))
        .await
        .ok_or_else(|| anyhow::anyhow!("the agent is not active"))?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker.agent_id, &key, "remember_card_decisions_around_gap")
        .await?;
    let mut gap = executor
        .gate_after_next_append(&worker.agent_id, is_card_decision_gap_marker)
        .await;
    let live_call = executor.invoke_and_await_agent_with_key(
        &component,
        &caller,
        &key,
        "remember_card_decisions_around_gap",
        data_value!(decision.operation().to_string(), target_worker.agent_id),
    );
    let change_wallet_in_gap = async {
        tokio::time::timeout(Duration::from_secs(60), gap.entered()).await?;
        match decision.installed_card_verb() {
            None => {
                owner
                    .primary()
                    .queue_card_revocations(&[root_card_id])
                    .await?;
            }
            Some(verb) => {
                let card = concrete_card_granting(root_card_id, verb);
                authority.add_card(card.clone());
                executor.queue_card_install(&worker.agent_id, card).await?;
            }
        }
        drop(gap);
        Ok::<_, anyhow::Error>(())
    };
    let (live, ()) = tokio::try_join!(live_call, change_wallet_in_gap)?;
    let live = live.into_typed::<Vec<String>>()?;
    assert_eq!(
        live,
        decision.live_outcomes(),
        "the card event must change only the second decision"
    );

    let entries = read_whole_oplog(&owner).await;
    let recorded = RecordedCardDecisions::find(&entries, &stored_key, decision)
        .ok_or_else(|| anyhow::anyhow!("the invocation was not started"))?;
    let oplog = owner.execution().oplog();
    for start in &recorded.decisions {
        let Some(OplogEntry::Start {
            request: Some(request),
            ..
        }) = entries.get(start)
        else {
            anyhow::bail!("the decision at {start} has no request");
        };
        let request = oplog
            .download_payload(request.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        let HostRequest::PermissionCardDecision(request) = request else {
            anyhow::bail!("the decision at {start} has request {request:?}");
        };
        assert_eq!(
            request.invocation_id,
            Some(stored_key),
            "the decision at {start} must name the invocation that made it"
        );
    }
    drop(oplog);
    drop(owner);
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority).await?;
    let reconstructed = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "remembered_card_decisions",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(
        reconstructed, live,
        "reconstruction must keep the outcome of each decision"
    );

    let marker = recorded
        .marker
        .ok_or_else(|| anyhow::anyhow!("the gap marker was not logged"))?;
    let first = recorded
        .decisions
        .iter()
        .copied()
        .rfind(|start| *start < marker)
        .ok_or_else(|| anyhow::anyhow!("the first decision is not recorded"))?;
    let second = recorded
        .decisions
        .iter()
        .copied()
        .find(|start| *start > marker)
        .ok_or_else(|| anyhow::anyhow!("the second decision is not recorded"))?;
    assert!(
        entries
            .range(first.next()..marker)
            .any(|(_, entry)| matches!(
                entry,
                OplogEntry::End { start_index, .. } if *start_index == first
            )),
        "the first decision must be completed before the gap"
    );
    assert!(
        entries
            .range(marker..second)
            .any(|(_, entry)| matches!(entry, OplogEntry::CardEventQueued { .. })),
        "the card event must be queued between the gap marker and the second decision"
    );
    Ok(())
}

/// The oplog positions of `remember_card_decisions_around_gap` in the invocation that `key`
/// started: the `Start` of each authorization decision of the operation, in order, and the
/// logged gap marker.
struct RecordedCardDecisions {
    decisions: Vec<OplogIndex>,
    marker: Option<OplogIndex>,
}

impl RecordedCardDecisions {
    fn find(
        entries: &std::collections::BTreeMap<OplogIndex, OplogEntry>,
        key: &golem_common::model::InvocationId,
        decision: CardDecision,
    ) -> Option<Self> {
        let started = entries.iter().find_map(|(index, entry)| {
            matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if idempotency_key == key
            )
            .then_some(*index)
        })?;
        let invocation = entries
            .range(started.next()..)
            .take_while(|(_, entry)| !matches!(entry, OplogEntry::AgentInvocationFinished { .. }));
        let mut recorded = Self {
            decisions: Vec::new(),
            marker: None,
        };
        for (index, entry) in invocation {
            match entry {
                OplogEntry::Start { function_name, .. }
                    if *function_name == decision.host_function() =>
                {
                    recorded.decisions.push(*index)
                }
                OplogEntry::Log { message, .. } if message == CARD_DECISION_GAP_MARKER => {
                    recorded.marker = Some(*index)
                }
                _ => {}
            }
        }
        Some(recorded)
    }
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_scope_derivation_keeps_its_outcome_after_a_later_revocation_on_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    card_decisions_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "derive-scope-decisions",
        CardDecision::DeriveScope,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn an_inspect_denial_keeps_its_outcome_after_a_later_grant_on_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    card_decisions_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "inspect-decisions",
        CardDecision::InspectCard,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_derive_denial_keeps_its_outcome_after_a_later_grant_on_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    card_decisions_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "derive-decisions",
        CardDecision::Derive,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_wallet_derivation_keeps_its_error_kind_after_a_later_install_on_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    card_decisions_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "derive-from-wallet-decisions",
        CardDecision::DeriveFromWallet,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn an_install_denial_keeps_its_outcome_after_a_later_grant_on_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    card_decisions_survive_reconstruction(
        last_unique_id,
        deps,
        host_api_tests,
        "install-decisions",
        CardDecision::InstallCard,
    )
    .await
}

/// A concrete card derived from `parent` that grants card inspection.
fn concrete_inspect_card(parent: CardId, expires_at: Option<jiff::Timestamp>) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: vec![parent],
        lower_positive: vec![
            parse_permission_fields("card", "*", "*", "inspect", "*")
                .expect("valid card inspection grant"),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at,
        system_card: false,
        managed_by: None,
    })
}

/// The cards of a wallet as the raw `self-wallet` labels them, with their ids
/// and parents, and the kinds the typed `permissions::wallet` reports; see
/// `labelled_wallet` in the host-api-tests component.
type LabelledWallet = (Vec<(String, SchemaCardId, Vec<SchemaCardId>)>, Vec<String>);

fn labelled_cards(wallet: LabelledWallet) -> Vec<(String, SchemaCardId, Vec<SchemaCardId>)> {
    let (cards, typed_kinds) = wallet;
    assert_eq!(
        cards
            .iter()
            .map(|(kind, _, _)| kind.clone())
            .collect::<Vec<_>>(),
        typed_kinds,
        "the typed wallet must report the kinds that self-wallet labels"
    );
    let mut cards = cards;
    cards.sort_by(|left, right| left.0.cmp(&right.0));
    cards
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn self_wallet_labels_concrete_template_and_lent_scope_cards(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "labelled-wallet-caller");
    let target_name = "labelled-wallet-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let root_card = configure_scope_card_root(&authority, &component, &caller)?;
    let root_card_id = SchemaCardId::from(root_card.0);
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, target.clone()).await?;

    let concrete_card = concrete_inspect_card(root_card, None);
    let concrete_card_id = SchemaCardId::from(concrete_card.card_id().0);
    authority.add_card(concrete_card.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, concrete_card)
        .await?;

    // The initial card is a template card; the installed card is concrete.
    let wallet = executor
        .invoke_and_await_agent(&component, &caller, "labelled_wallet", data_value!())
        .await?
        .into_typed::<LabelledWallet>()?;
    assert_eq!(
        labelled_cards(wallet),
        vec![
            (
                "concrete".to_string(),
                concrete_card_id,
                vec![root_card_id.clone()]
            ),
            ("template".to_string(), root_card_id.clone(), vec![]),
        ]
    );

    // A callee that may inspect cards lists the lent scope card as a scope
    // entry next to its own template card.
    let wallet = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lend_scope_to_wallet_lister",
            data_value!(target_name),
        )
        .await?
        .into_typed::<LabelledWallet>()?;
    let cards = labelled_cards(wallet);
    let [(scope_kind, scope_card_id, scope_parents), template] = cards.as_slice() else {
        panic!("the callee must list its template card and the lent scope card: {cards:?}");
    };
    assert_eq!(scope_kind, "scope");
    assert_eq!(scope_parents, &vec![root_card_id.clone()]);
    assert_ne!(scope_card_id, &root_card_id);
    assert_eq!(
        template,
        &("template".to_string(), root_card_id.clone(), vec![])
    );
    assert_scope_absent(&executor, &component, &target, scope_card_id.clone()).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_card_reports_the_earliest_root_expiry_to_its_deriver_and_callee(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "expiring-scope-caller");
    let target_name = "expiring-scope-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let root_card = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, target.clone()).await?;

    // The scope-card parents are, in this order, concrete cards that expire
    // after two hours, one hour and three hours, then the initial card, which
    // does not expire. Only the minimum gives one hour: the first, the last
    // and the latest expiring parent all differ from it.
    // Whole seconds, so the expiry survives any timestamp encoding unchanged.
    let now = jiff::Timestamp::new(jiff::Timestamp::now().as_second(), 0)
        .expect("the current time is a valid timestamp");
    let earliest_expiry = now + jiff::SignedDuration::from_hours(1);
    let parent_expiries = [
        now + jiff::SignedDuration::from_hours(2),
        earliest_expiry,
        now + jiff::SignedDuration::from_hours(3),
    ];
    for expires_at in parent_expiries {
        let card = concrete_inspect_card(root_card, Some(expires_at));
        authority.add_card(card.clone());
        executor
            .queue_card_install(&caller_worker.agent_id, card)
            .await?;
    }
    let parent_expiries = parent_expiries
        .iter()
        .map(|expires_at| {
            (
                expires_at.as_second(),
                expires_at.subsec_nanosecond() as u32,
            )
        })
        .collect::<Vec<_>>();
    let expected = Some((
        earliest_expiry.as_second(),
        earliest_expiry.subsec_nanosecond() as u32,
    ));

    let (earliest, scope_expiry, (listed, callee_expiry)) = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "expiring_scope_expiries",
            data_value!(target_name, parent_expiries),
        )
        .await?
        .into_typed::<(
            Option<(i64, u32)>,
            Option<(i64, u32)>,
            (bool, Option<(i64, u32)>),
        )>()?;
    assert_eq!(
        earliest, expected,
        "the guest must see the expiry of the one-hour parent"
    );
    assert_eq!(
        scope_expiry, expected,
        "the scope card must expire with its earliest expiring root"
    );
    assert!(
        listed,
        "a callee with card:inspect must list the lent scope card"
    );
    assert_eq!(
        callee_expiry, expected,
        "the callee must see the expiry of the lent scope card"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_cards_reject_non_await_and_persistent_arguments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "rejection-caller");
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;

    let invoke_denied = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "invoke_scope_is_denied",
            data_value!("rejection-target"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(invoke_denied, "fire-and-forget scope card should be denied");

    let persistent_denied = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "persistent_scope_is_denied",
            data_value!("rejection-target"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        persistent_denied,
        "a persistent card must not be accepted as the scope-card argument"
    );

    let persistent_async_denied = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "persistent_async_scope_is_denied",
            data_value!("rejection-target"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        persistent_async_denied,
        "async-invoke-and-await must deny a persistent scope-card argument without trapping"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let wallet_cards = executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert!(
        wallet_cards > 0,
        "the caller must recover by replaying the recorded async scope-card denial"
    );

    for (method, caller_name) in [
        ("schedule_scope", "schedule-caller"),
        ("schedule_cancelable_scope", "cancelable-schedule-caller"),
    ] {
        let schedule_caller = agent_key!("ScopeCardAgent", caller_name);
        executor
            .start_agent(&component.id, schedule_caller.clone())
            .await?;
        let error = executor
            .invoke_and_await_agent(
                &component,
                &schedule_caller,
                method,
                data_value!("rejection-target"),
            )
            .await
            .expect_err("scheduled scope-card invocation should fail");
        assert!(
            error.to_string().contains("does not accept scope cards"),
            "unexpected {method} error: {error:#}"
        );
    }

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_card_revocation_removes_authority_at_the_next_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "revocation-caller");
    let target_name = "revocation-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &target, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(target_name, release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "invoke_scope_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(
            &target_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;
    authority.revoke();
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    let (before, after, scope_card_id) = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "invoke_scope_after_promise",
            params,
        )
        .await?
        .into_typed::<(bool, bool, SchemaCardId)>()?;
    assert_eq!((before, after), (true, false));
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;

    let target_oplog = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    assert!(target_oplog.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::CardRevokedCascade(params)
            if params.revoked_card_ids.contains(&root_card_id)
    )));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_card_delivery_and_cleanup_survive_crash_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "replay-caller");
    let target_name = "replay-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &target, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(target_name, release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "invoke_scope_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(
            &target_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;
    let caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let creation_start = caller_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::rpc::wasm-rpc::upsert" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the first admitted RPC call must durably record target creation");
    let creation_response = caller_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == creation_start => {
                params.response.clone()
            }
            _ => None,
        })
        .expect("the creation decision must complete before RPC dispatch");
    let creation_response = HostResponseGolemRpcCreate::from_value(creation_response.value())?;
    let persisted_fingerprint = creation_response
        .result
        .expect("the admitted creation must persist its target fingerprint");
    assert!(!persisted_fingerprint.0.is_nil());
    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority).await?;
    executor
        .wait_for_status(
            &target_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let (before, after, scope_card_id) = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "invoke_scope_after_promise",
            params,
        )
        .await?
        .into_typed::<(bool, bool, SchemaCardId)>()?;
    assert_eq!((before, after), (true, true));
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;
    let replayed_caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let invocation_start = replayed_caller_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the admitted RPC call must have a durable invocation Start");
    assert!(
        creation_start < invocation_start,
        "target creation must be durable before the invocation Start"
    );
    assert_eq!(
        replayed_caller_oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::rpc::wasm-rpc::upsert"
            ))
            .count(),
        1,
        "restart must replay the recorded creation and validate its fingerprint without appending a duplicate"
    );
    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn outbound_rpc_create_requires_whole_agent_authority_for_the_concrete_child(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for resource in ["*", "get_self_uri"] {
        let context = TestContext::new(last_unique_id);
        let authority = Arc::new(ScopeCardAuthority::default());
        let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
        let allowed_child = crate::agent::keyed_agent_id(
            context.default_environment_id,
            &agent_key!("GolemHostApi", "allowed-child"),
        );
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .unique()
            .without_default_host_permissions("GolemHostApi")
            .update_agent_provision_config("GolemHostApi", |config| {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .retain(|permission| {
                        !matches!(permission, PolymorphicPermissionPattern::Agent(_))
                    });
                config.initial_permissions.lower_bound.positive.extend([
                    parse_polymorphic_permission("agent(?agent) @ * : view : *")
                        .expect("valid self-view permission"),
                    parse_polymorphic_permission(&format!(
                        "agent(?component/{}) @ * : invoke : {resource}",
                        allowed_child.agent_id
                    ))
                    .expect("valid concrete-child invocation permission"),
                ]);
            })
            .store()
            .await?;
        let caller = agent_key!("GolemHostApi", "concrete-create-caller");
        configure_scope_card_root(&authority, &component, &caller)?;
        executor.start_agent(&component.id, caller.clone()).await?;
        for name in ["allowed-child", "other-child"] {
            let child = crate::agent::keyed_agent_id(
                component.environment_id,
                &agent_key!("GolemHostApi", name),
            );
            let result = executor
                .invoke_and_await_agent(
                    &component,
                    &caller,
                    "outbound_agent_rpc_invoke_and_await_result",
                    data_value!("GolemHostApi", name, "get_self_uri"),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            let allowed = resource == "*" && name == "allowed-child";
            if allowed {
                assert_eq!(result, Ok(()));
                assert!(executor.get_worker_metadata_opt(&child).await?.is_some());
                let history = executor.stored_oplog(&child.agent_id).await;
                assert_eq!(
                    history
                        .iter()
                        .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
                        .count(),
                    2,
                    "one constructor and one method must execute"
                );
            } else {
                assert!(
                    result.as_ref().is_err_and(|error| error.contains("Denied")),
                    "resource={resource}, child={name}: {result:?}"
                );
                assert!(executor.get_worker_metadata_opt(&child).await?.is_none());
            }
        }
        executor.shutdown_and_wait_for_invocation_loops().await?;
    }
    Ok(())
}

/// Calls an unkeyed and a keyed `GolemHostApi` agent over RPC from a caller whose card grants
/// agent invocation only through `type_grant`, and returns both results.
async fn rpc_with_only_a_type_invoke_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    type_grant: Option<&str>,
) -> anyhow::Result<(Result<(), String>, Result<(), String>)> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let type_grant = type_grant
        .map(|grant| parse_polymorphic_permission(grant).expect("valid type invoke grant"));
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive
                .retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
            positive.push(
                parse_polymorphic_permission("agent(?agent) @ * : view : *")
                    .expect("valid self-view permission"),
            );
            positive.extend(type_grant);
        })
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "type-grant-rpc-caller");
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let unkeyed_target = executor
        .create_unkeyed_agent(
            &component.id,
            None,
            agent_key!("GolemHostApi", "type-grant-rpc-target"),
            HashMap::new(),
        )
        .await?;

    let unkeyed = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "outbound_agent_rpc_invoke_by_id_and_await_result",
            data_value!("GolemHostApi", unkeyed_target.agent_id.0, "get_self_uri"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    let keyed = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "outbound_agent_rpc_invoke_and_await_result",
            data_value!("GolemHostApi", "type-grant-rpc-target", "get_self_uri"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok((unkeyed, keyed))
}

/// Guards the type-name match of `Type(*)` owners: an unkeyed agent of the type is covered like
/// a keyed one.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn type_wildcard_invoke_grant_covers_unkeyed_and_keyed_rpc_targets(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (unkeyed, keyed) = rpc_with_only_a_type_invoke_grant(
        last_unique_id,
        deps,
        host_api_tests,
        Some("agent(?component/GolemHostApi(*)) @ * : invoke : *"),
    )
    .await?;
    assert_eq!(
        unkeyed,
        Ok(()),
        "a GolemHostApi(*) grant must reach an unkeyed agent"
    );
    assert_eq!(
        keyed,
        Ok(()),
        "a GolemHostApi(*) grant must reach a keyed agent"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn unkeyed_rpc_target_is_denied_without_an_invoke_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (unkeyed, keyed) =
        rpc_with_only_a_type_invoke_grant(last_unique_id, deps, host_api_tests, None).await?;
    for (target, result) in [("unkeyed", unkeyed), ("keyed", keyed)] {
        assert!(
            result.as_ref().is_err_and(|error| error.contains("Denied")),
            "RPC to a {target} agent without an invoke grant must be denied, got {result:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn outbound_rpc_denial_replays_without_activating_the_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission("agent(?agent) @ * : view : *")
                    .expect("valid self-view permission"),
            );
        })
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "durable-rpc-denial-caller");
    let target = agent_key!("GolemHostApi", "durable-rpc-denial-target");
    let target_id = crate::agent::keyed_agent_id(component.environment_id, &target);
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let invocation_key = IdempotencyKey::fresh();
    let params = data_value!("GolemHostApi", "durable-rpc-denial-target", "get_self_uri");

    let denied = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params.clone(),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied.as_ref().is_err_and(|error| error.contains("Denied")),
        "outbound RPC must return a typed denial, got {denied:?}"
    );
    assert!(
        executor
            .get_worker_metadata_opt(&target_id)
            .await?
            .is_none(),
        "authorization denial must occur before target creation"
    );

    let caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let creation_starts: Vec<_> = caller_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::rpc::wasm-rpc::upsert" =>
            {
                Some((entry.oplog_index, params.request.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(creation_starts.len(), 1);
    let (creation_start, creation_request) = &creation_starts[0];
    let creation_request = creation_request
        .as_ref()
        .expect("creation Start must persist its target");
    let creation_request = HostRequestGolemRpcCreate::from_value(creation_request.value())?;
    assert_eq!(creation_request.remote_agent_id, target_id.agent_id);
    let creation_response = caller_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == *creation_start => {
                params.response.clone()
            }
            _ => None,
        })
        .expect("creation denial must have a durable End response");
    let creation_response = HostResponseGolemRpcCreate::from_value(creation_response.value())?;
    assert!(matches!(
        creation_response.result,
        Err(SerializableRpcError::Denied { .. })
    ));
    assert!(
        caller_oplog.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::rpc::wasm-rpc::invoke_and_await"
        )),
        "a denied creation must not open the invocation durable call"
    );
    drop(executor);

    authority.revoke();
    let executor = start_scope_card_executor(deps, &context, authority).await?;
    let replayed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params,
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(replayed, denied);
    assert!(
        executor
            .get_worker_metadata_opt(&target_id)
            .await?
            .is_none(),
        "replaying a recorded denial must not activate the target"
    );
    let replayed_caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        replayed_caller_oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::rpc::wasm-rpc::upsert"
            ))
            .count(),
        1,
        "replay must consume the recorded denial without appending another creation decision"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn queued_wallet_revocation_updates_cached_authorization_at_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "wallet-revocation-caller");
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;

    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "derive_from_wallet_denial",
                data_value!(),
            )
            .await?
            .into_typed::<Option<String>>()?,
        None,
        "the cached surface must initially authorize wallet derivation"
    );

    authority.revoke();
    executor
        .queue_card_revocation(&caller_worker.agent_id, root_card_id)
        .await?;

    let denial = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?
        .expect("the queued revocation must deny wallet derivation");
    assert!(
        denial.contains("NotPermitted") && denial.contains("card:derive is not permitted"),
        "unexpected wallet derivation denial: {denial}"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let caller_worker = crate::agent::keyed_agent_id(component.environment_id, &caller);
    let replayed_denial = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?;
    assert!(
        replayed_denial.is_some(),
        "the caller must replay its earlier denials and stay denied after recovery"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::CardRevokedCascade(params)
            if params.revoked_card_ids.contains(&root_card_id)
    )));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn revoke_does_not_use_authority_revoked_before_its_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(parse_polymorphic_permission("card(*) @ * : revoke : *").unwrap());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "stale-revoke-authority-caller");
    let authority_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_card = registry_test_card();
    let target_card_id = target_card.card_id();
    authority.add_card(target_card.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, target_card)
        .await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(SchemaCardId::from(target_card_id.0), release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "revoke_card_after_promise_is_denied",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(
            &caller_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;

    authority.reset_check_cards_count();
    authority.revoke();
    executor
        .queue_card_revocation(&caller_worker.agent_id, authority_card_id)
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    assert!(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller,
                &key,
                "revoke_card_after_promise_is_denied",
                params,
            )
            .await?
            .into_typed::<bool>()?,
        "revoked authority must not authorize revoking a separately possessed card"
    );
    assert_eq!(
        authority.revoke_card_count(),
        0,
        "denied revoke must not reach the registry card service"
    );
    let check_cards_count = authority.check_cards_count();
    assert!(
        check_cards_count <= 1,
        "only replay-to-live recovery may check card liveness; revoke authorization added a full-wallet check ({check_cards_count} checks observed)"
    );

    let target_is_still_installed = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "has_card",
            data_value!(SchemaCardId::from(target_card_id.0)),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        target_is_still_installed,
        "the denied target must remain installed"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::CardRevokedCascade(params)
            if params.revoked_card_ids.contains(&authority_card_id)
    )));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn ephemeral_guest_revoke_publishes_its_cascade_before_the_revoke_completes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("EphemeralScopeCardAgent", |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.extend(scope_card_initial_permissions());
            positive.push(parse_polymorphic_permission("card(*) @ * : revoke : *").unwrap());
        })
        .store()
        .await?;
    let logical_agent = agent_key!("EphemeralScopeCardAgent", "guest-revoke-publication");
    let root_card_id = configure_scope_card_root(&authority, &component, &logical_agent)?;
    let key = IdempotencyKey::fresh();
    let agent = logical_agent;
    let worker = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &agent,
        &key,
        "revoke_card_by_id",
    );

    let is_pending_root_revocation = |pending: &PendingCardEventRef| {
        matches!(
            &pending.event,
            QueuedCardEvent::Revoke(event) if event.card_id == root_card_id
        )
    };
    let mut revoke_card_gate = authority.gate_revoke_card();
    let mut record_revoked_cards_gate = authority.gate_record_revoked_cards();
    let invocation = executor.invoke_and_await_agent_with_key(
        &component,
        &agent,
        &key,
        "revoke_card_by_id",
        data_value!(SchemaCardId::from(root_card_id.0)),
    );
    let executor = &executor;
    let worker = &worker.agent_id;
    // Owning the gate handles releases both paused calls when the observation ends early.
    let observation = async move {
        // The registry revocation of the root card reaches the agent while its own revoke of the
        // same card is in flight, so the cascade of the guest revoke has a pending event to clear.
        revoke_card_gate.entered().await?;
        executor.queue_card_revocation(worker, root_card_id).await?;
        let status = executor.attached_agent_status(worker).await?;
        anyhow::ensure!(
            status
                .pending_card_events
                .iter()
                .any(is_pending_root_revocation),
            "the registry revocation must be pending before the guest revoke completes"
        );
        revoke_card_gate.release();

        // The finish commit of an ephemeral durable call does not fold the status, so only the
        // cascade itself can publish the revocation before the guest revoke returns.
        record_revoked_cards_gate.entered().await?;
        let status = executor.attached_agent_status(worker).await?;
        record_revoked_cards_gate.release();
        anyhow::ensure!(
            !status
                .pending_card_events
                .iter()
                .any(is_pending_root_revocation),
            "the guest revoke cascade must clear the pending registry revocation before the \
             revoke completes"
        );
        anyhow::ensure!(
            status.revoked_cards.contains(&root_card_id),
            "the guest revoke cascade must be folded into the agent status before the revoke \
             completes"
        );
        Ok(())
    };
    let (result, observed) = tokio::join!(invocation, observation);
    observed?;
    assert_eq!(result?.into_typed::<u32>()?, 1);
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn queued_wallet_revocation_precedes_the_next_accessor_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "accessor-revocation-caller");
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    authority.revoke();
    executor
        .queue_card_revocation(&caller_worker.agent_id, root_card_id)
        .await?;
    assert!(
        executor
            .invoke_and_await_agent(&component, &caller, "await_release", data_value!(release))
            .await?
            .into_typed::<bool>()?
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let queued_index = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::CardEventQueued(params)
                if matches!(
                    &params.event,
                    PublicQueuedCardEvent::Revoke(event) if event.card_id == root_card_id
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the revocation must have a durable arrival record");
    let cascade_index = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::CardRevokedCascade(params)
                if params.revoked_card_ids.contains(&root_card_id) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the accessor boundary must apply the queued revocation");
    let next_start_index = oplog
        .iter()
        .find_map(|entry| {
            (entry.oplog_index > queued_index && matches!(&entry.entry, PublicOplogEntry::Start(_)))
                .then_some(entry.oplog_index)
        })
        .expect("the promise await must append a durable start");
    assert!(
        queued_index < cascade_index && cascade_index < next_start_index,
        "expected queued revocation {queued_index} < cascade {cascade_index} < accessor start {next_start_index}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn accessor_boundary_preserves_install_before_revoke_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "accessor-install-revoke-order");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    let root_card = authority.root_card().expect("root card must be configured");
    let root_card_id = root_card.card_id();
    executor
        .queue_card_install(&caller_worker.agent_id, root_card)
        .await?;
    executor
        .queue_card_revocation(&caller_worker.agent_id, root_card_id)
        .await?;

    assert!(
        executor
            .invoke_and_await_agent(&component, &caller, "await_release", data_value!(release))
            .await?
            .into_typed::<bool>()?
    );

    let wallet_card_count = executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        wallet_card_count, 0,
        "an install followed by a revoke must leave the card revoked"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn runtime_card_audit_recovers_after_unrelated_committed_hint(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "audit-recovery-after-hint");
    configure_scope_card_root(&authority, &component, &caller)?;
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor.gate_next_call_end(&worker.agent_id, true).await;
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_before_promise",
            data_value!(release.clone()),
        )
        .await?;
    let start = loop {
        tokio::time::timeout(Duration::from_secs(10), gate.entered()).await?;
        let start = gate.start_index();
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        if entries.iter().any(|entry| {
            entry.oplog_index == start
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name.ends_with("::persist-derived-card"))
        }) {
            break start;
        }
        let next = executor.gate_next_call_end(&worker.agent_id, true).await;
        drop(gate);
        gate = next;
    };
    let queued = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &queued,
            "wallet_card_count",
            data_value!(),
        )
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let end = entries
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start))
        .expect("the gated creation End is committed")
        .oplog_index;
    assert!(entries.iter().any(|entry| entry.oplog_index > end
        && matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(_))));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::CardDerived(_)))
    );
    assert_eq!(authority.create_card_count.load(Ordering::SeqCst), 1);
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_before_promise",
            data_value!(release),
        )
        .await?
        .into_typed::<SchemaCardId>()?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &queued,
            "wallet_card_count",
            data_value!(),
        )
        .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(authority.create_card_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(params) if params.start_index == start))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::CardDerived(_)))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn replayed_wallet_authorization_uses_pinned_cards_until_live_transition(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "wallet-replay-caller");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_before_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(
            &caller_worker,
            AgentStatus::Suspended,
            Duration::from_secs(10),
        )
        .await?;
    drop(executor);

    authority.revoke();
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    authority.reset_check_cards_count();
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let _derived_card_id = executor
        .invoke_and_await_agent_with_key(&component, &caller, &key, "derive_before_promise", params)
        .await?
        .into_typed::<SchemaCardId>()?;

    // The awaited promise completes inside the host call that ends replay, so the invocation
    // result is published before the worker reaches its next card-event boundary and runs the
    // replay-to-live liveness check. Wait for that check instead of racing it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while authority.check_cards_count() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        authority.check_cards_count(),
        1,
        "replay must not query registry liveness; only the replay-to-live transition may do so"
    );
    let denial = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?
        .expect("the revoked card must stop authorizing new live invocations");
    assert!(
        denial.contains("NotPermitted") && denial.contains("card:derive is not permitted"),
        "unexpected wallet derivation denial: {denial}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn tool_card_derivations_freeze_aliases_across_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::tool::ToolName;
    use golem_common::schema::tool::{Doc, OptionShape, OptionSpec};
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let service = Arc::new(TestEnvironmentStateService::default());
    let authority_for_service = authority.clone();
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(service.clone()),
        create_card_service: Some(Arc::new(move || {
            Arc::new(ScopeCardService {
                authority: authority_for_service.clone(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component =
        executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name("tool-card-replay")
            .update_agent_provision_config("ScopeCardAgent", |config| {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .extend(scope_card_initial_permissions());
                config.initial_permissions.lower_bound.positive.push(
                    parse_polymorphic_permission("tool(*/*/*/*/*) @ * : invoke : *").unwrap(),
                );
            })
            .store()
            .await?;
    let tool_component = ComponentId::new();
    let state = |revision, long: &str| {
        let mut state = deployment_state(
            &AgentTypeName("ScopeCardAgent".into()),
            revision,
            1_u64.try_into().unwrap(),
            &[("tool", tool_component, true)],
        );
        state
            .registered_tools
            .get_mut(&ToolName::try_from("tool").unwrap())
            .unwrap()
            .registration
            .definition
            .commands
            .nodes[0]
            .body
            .as_mut()
            .unwrap()
            .options
            .push(OptionSpec {
                long: long.into(),
                short: Some('p'),
                aliases: vec![],
                doc: Doc::default(),
                value_name: None,
                shape: OptionShape::Scalar(SchemaType::string()),
                default: None,
                required: false,
                env_var: None,
            });
        state
    };
    service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(state(1, "path")),
    );
    let caller = agent_key!("ScopeCardAgent", "tool-cards");
    configure_scope_card_root(&authority, &component, &caller)?;
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &caller, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(
        "test@golem/test-app/test-env/tool-card-replay/tool".to_string(),
        release.clone()
    );
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_tool_cards_before_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(15))
        .await?;
    assert_eq!(
        service.tool_deployment_calls(),
        3,
        "one definition observation per derivation, shared across all four bounds"
    );
    let created_count = authority.create_card_count.load(Ordering::SeqCst);
    assert_eq!(created_count, 3);
    drop(executor);

    service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(state(2, "output")),
    );
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let resources = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_tool_cards_before_promise",
            params,
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(
        resources,
        [
            ". --path=**",
            ". --path=/private/**",
            ". --path=**",
            ". --path=/private/**"
        ]
        .repeat(3)
    );
    assert_eq!(
        service.tool_deployment_calls(),
        3,
        "replay must not discover current alias mappings"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_count,
        "completed card writes must not repeat"
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn repeated_authorization_does_not_revalidate_wallet_or_scope_roots(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "authorization-cost-caller");
    let target_name = "authorization-cost-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, target).await?;

    authority.reset_check_cards_count();
    let wallet_card_count = executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(wallet_card_count, 1);
    let introspection_checks = authority.check_cards_count();
    assert!(introspection_checks > 0);

    authority.reset_check_cards_count();
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "authorize_repeatedly",
                data_value!(5u32),
            )
            .await?
            .into_typed::<bool>()?
    );
    // The inspection that selects the retained grant and each of the five repeated inspections
    // record one liveness check of their own handle.
    assert_eq!(
        authority.check_cards_count(),
        introspection_checks + 6,
        "repeated inspect and derive authorization must add no full-wallet liveness checks"
    );

    authority.reset_check_cards_count();
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "repeated_scope_inspection_through_default_scope_card",
                data_value!(target_name, 0u32),
            )
            .await?
            .into_typed::<bool>()?
    );
    let scope_admission_checks = authority.check_cards_count();
    assert!(scope_admission_checks > 0);

    authority.reset_check_cards_count();
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "repeated_scope_inspection_through_default_scope_card",
                data_value!(target_name, 5u32),
            )
            .await?
            .into_typed::<bool>()?
    );
    // Each of the five inspections records one liveness check of its own handle.
    assert_eq!(
        authority.check_cards_count(),
        scope_admission_checks + 5,
        "repeated scoped authorization must add no root-card liveness checks after admission"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_tcp_default_denial_is_durable_and_does_not_reach_the_backend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "permission-denial");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation_key = IdempotencyKey::fresh();

    let denied = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        denied
            .as_ref()
            .expect_err("network access must default to deny")
            .contains("AccessDenied")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "a denied connect must not reach the TCP backend"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let connect_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "sockets::types::tcp-socket::connect" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("denial must have a durable connect Start");
    let recorded_response = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == connect_start => {
                params.response.clone()
            }
            _ => None,
        })
        .expect("denial must have a durable connect End response");
    let expected_response: HostResponse = HostResponseP3SocketsTcpConnect {
        result: Err(SerializableP3SocketErrorCode::AccessDenied),
        closed: false,
    }
    .into();
    assert_eq!(
        recorded_response,
        expected_response.into_typed_schema_value()?,
        "the durable terminal must contain the guest-visible typed denial"
    );

    drop(executor);
    authority.revoke();
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    authority.reset_check_cards_count();
    let replayed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(replayed, denied);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "replaying a denied connect must not reach the TCP backend"
    );
    assert_eq!(
        authority.check_cards_count(),
        0,
        "replaying a recorded denial must not consult current card authority"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_tcp_denial_survives_recovery_before_start_and_before_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let connection_count = Arc::new(AtomicUsize::new(0));
    let server_count = connection_count.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            server_count.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(b"unauthorized backend access").await;
            let _ = stream.shutdown().await;
        }
    });

    for retain_start in [false, true] {
        let caller = agent_key!(
            "Networking",
            format!("denied-connect-prefix-{retain_start}")
        );
        configure_scope_card_root(&authority, &component, &caller)?;
        let worker = executor.start_agent(&component.id, caller.clone()).await?;
        // Establish completed history without adding a host call before connect in the guest.
        let prior = executor
            .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            prior
                .as_ref()
                .is_err_and(|error| error.contains("AccessDenied"))
        );
        let denied = executor
            .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            denied
                .as_ref()
                .is_err_and(|error| error.contains("AccessDenied"))
        );
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let original_tip = oplog
            .last()
            .expect("the invocation must be recorded")
            .oplog_index;
        let start = oplog
            .iter()
            .rev()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(params)
                        if params.function_name == "sockets::types::tcp-socket::connect"
                )
            })
            .expect("the denied connect must have a Start");
        let cut = if retain_start {
            start.oplog_index
        } else {
            start.oplog_index.previous()
        };
        // Keep the invocation, but remove either the connect itself or its terminal.
        // Revert unloads the Store and recovery consumes this exact prefix.
        assert!(
            oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::End(_) if entry.oplog_index < start.oplog_index
            )),
            "the connect must follow recorded host-call history"
        );
        executor
            .revert(
                &worker,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await?;
        // A fresh invocation forces reconstruction of the unfinished invocation first.
        let fresh = executor
            .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            fresh
                .as_ref()
                .is_err_and(|error| error.contains("AccessDenied"))
        );
        assert_eq!(
            connection_count.load(Ordering::SeqCst),
            0,
            "recovery at retain_start={retain_start} must not connect to the backend"
        );
        let recovered = executor.get_oplog(&worker, cut).await?;
        let recovered_start = recovered
            .iter()
            .filter(|entry| {
                if retain_start {
                    entry.oplog_index == start.oplog_index
                } else {
                    entry.oplog_index > original_tip
                }
            })
            .find(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(params)
                        if params.function_name == "sockets::types::tcp-socket::connect"
                )
            })
            .expect("recovery must retain or append the connect Start");
        let fresh_invocation = recovered
            .iter()
            .find(|entry| {
                entry.oplog_index > original_tip
                    && matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            })
            .expect("the fresh invocation must be recorded");
        assert!(
            recovered_start.oplog_index < fresh_invocation.oplog_index,
            "the denied Start must belong to recovery, not the fresh invocation"
        );
        let PublicOplogEntry::Start(params) = &recovered_start.entry else {
            unreachable!()
        };
        assert!(
            params.denial.is_some(),
            "the recovered Start must record denial"
        );
        let response = recovered
            .iter()
            .filter(|entry| entry.oplog_index > original_tip)
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) if end.start_index == recovered_start.oplog_index => {
                    end.response.as_ref()
                }
                _ => None,
            })
            .expect("recovery must complete the denied connect");
        assert_eq!(
            HostResponseP3SocketsTcpConnect::from_value(response.value())?.result,
            Err(SerializableP3SocketErrorCode::AccessDenied),
            "the unfinished invocation must recover with a guest-visible denial"
        );
    }
    server.abort();
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p2_tcp_connect_denial_is_recorded_and_does_not_reach_the_backend_on_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "p2-tcp-permission-denial");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation_key = IdempotencyKey::fresh();

    let denied = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "probe_p2",
            data_value!("tcp-start-connect", "", port, Vec::<u8>::new()),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        denied
            .as_ref()
            .is_err_and(|error| normalized_error_contains(error, "accessdenied")),
        "a P2 TCP connect without a grant must return AccessDenied, got {denied:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "a denied connect must not reach the TCP backend"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let check_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "sockets::tcp::permissions::check-connect" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the denied connect must record its permission check");
    let check_response = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == check_start => {
                params.response.clone()
            }
            _ => None,
        })
        .expect("the permission check recorded at {check_start} must be complete");
    assert!(
        HostResponsePermissionCheck::from_value(check_response.value())?
            .result
            .is_err(),
        "the permission check must record the denial"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let replayed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "probe_p2",
            data_value!("tcp-start-connect", "", port, Vec::<u8>::new()),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(replayed, denied);
    // Replay runs the guest again; a denial replayed as allowed would connect now.
    let after_restart = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "probe_p2",
            data_value!("resolve-addresses", "localhost", 0u16, Vec::<u8>::new()),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        after_restart.is_err(),
        "the new probe must be denied, got {after_restart:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err(),
        "replaying a denied connect must not reach the TCP backend"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p2_udp_denials_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "udp-permission-replay");
    configure_scope_card_root(&authority, &component, &caller)?;
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let port = receiver.local_addr()?.port();
    for operation in ["udp-stream-send", "udp-unconnected-send"] {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "probe_p2",
                data_value!(operation, "", port, vec![42u8]),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            result
                .as_ref()
                .is_err_and(|error| normalized_error_contains(error, "accessdenied"))
        );
    }
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let checks = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "sockets::udp::permissions::check" =>
            {
                Some(start)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|start| start.denial.is_some()));

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority).await?;
    // A new invocation reconstructs both denied operations before doing any new work.
    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "probe_p2",
            data_value!("resolve-addresses", "localhost", 0u16, Vec::<u8>::new()),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(result.is_err());
    let mut datagram = [0; 64];
    assert!(
        tokio::time::timeout(Duration::from_millis(200), receiver.recv(&mut datagram))
            .await
            .is_err(),
        "neither live nor replayed denied UDP operations may send a datagram"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_tcp_replay_keeps_an_admitted_result_after_revocation_and_denies_new_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let connection_count = Arc::new(AtomicUsize::new(0));
    let server_count = connection_count.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            server_count.fetch_add(1, Ordering::SeqCst);
            if stream.write_all(b"authorized").await.is_err() {
                break;
            }
            let _ = stream.shutdown().await;
        }
    });

    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .update_agent_provision_config("Networking", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(p3_tcp_permission(port));
        })
        .store()
        .await?;
    let caller = agent_key!("Networking", "permission-replay");
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let invocation_key = IdempotencyKey::fresh();

    let first = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(first, Ok("authorized".to_string()));
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);

    drop(executor);
    authority.revoke();
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    authority.reset_check_cards_count();
    let replayed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(replayed, first);
    assert_eq!(
        connection_count.load(Ordering::SeqCst),
        1,
        "replay must not reconnect after authority was revoked"
    );

    let denied = executor
        .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        denied
            .expect_err("new work must observe the revocation")
            .contains("AccessDenied")
    );
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);
    assert_eq!(authority.check_cards_count(), 1);

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::CardRevokedCascade(params)
            if params.revoked_card_ids.contains(&root_card_id)
    )));
    server.abort();
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_tcp_expiration_is_enforced_at_the_first_due_live_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let connection_count = Arc::new(AtomicUsize::new(0));
    let server_count = connection_count.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            server_count.fetch_add(1, Ordering::SeqCst);
            if stream.write_all(b"authorized").await.is_err() {
                break;
            }
            let _ = stream.shutdown().await;
        }
    });

    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "permission-expiration");
    configure_scope_card_root(&authority, &component, &caller)?;
    let expiration = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30);
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let expiring_card = StoredCard::Polymorphic(PolymorphicCard {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![p3_tcp_permission(port)],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: Some(expiration),
        system_card: false,
    });
    authority.add_card(expiring_card.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, expiring_card)
        .await?;

    let first = executor
        .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(first, Ok("authorized".to_string()));
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);

    tokio::time::sleep(
        (expiration - jiff::Timestamp::now())
            .try_into()
            .unwrap_or_default(),
    )
    .await;
    let denied = executor
        .invoke_and_await_agent(&component, &caller, "tcp_collect_p3", data_value!(port))
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        denied
            .expect_err("new work at the expiration boundary must be denied")
            .contains("AccessDenied")
    );
    assert_eq!(
        connection_count.load(Ordering::SeqCst),
        1,
        "the expired operation must not reach the TCP backend"
    );
    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::CardExpired(_)))
    );
    server.abort();
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn filesystem_admitted_write_stream_survives_revocation_and_crash_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .update_agent_provision_config("FileSystem", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(filesystem_permission("write", "/admitted.txt"));
        })
        .store()
        .await?;
    let agent_id = agent_key!("FileSystem", "admitted-stream-replay");
    configure_scope_card_root(&authority, &component, &agent_id)?;
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let release = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "create_release_promise",
            data_value!(),
        )
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!("/admitted.txt", "admitted", release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "write_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    drop(executor);

    authority.revoke();
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    authority.reset_check_cards_count();
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let replayed = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "write_after_promise", params)
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(replayed, Ok(()));
    let admitted_contents = executor
        .get_file_contents(&worker_id, "/admitted.txt")
        .await?;
    assert_eq!(admitted_contents.as_ref(), b"admitted");

    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "write_zeroes_to_file_via_stream",
            data_value!("/denied.txt", 1u64),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    let denial = denied.expect_err("a new stream must observe revocation");
    assert!(
        denial
            .chars()
            .filter(|char| char.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
            .contains("notpermitted"),
        "expected typed NotPermitted denial, got {denial}"
    );
    assert!(
        executor
            .get_file_contents(&worker_id, "/denied.txt")
            .await
            .is_err(),
        "denied stream creation must not create a file"
    );
    assert_eq!(
        authority.check_cards_count(),
        1,
        "replay must retain stream admission without reauthorizing it"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn cache_vacancy_admission_survives_revocation_and_denies_new_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let cache_bucket = "__golem_wasi_keyvalue_cache";
    let key = "admitted-vacancy";
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .update_agent_provision_config("KeyValue", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                kv_permission("read", cache_bucket, key),
                kv_permission("write", cache_bucket, key),
            ]);
        })
        .store()
        .await?;
    let agent = agent_key!("KeyValue", "admitted-cache-vacancy");
    let root_card_id = configure_scope_card_root(&authority, &component, &agent)?;
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let invocation_key = IdempotencyKey::fresh();
    let params = data_value!(key, vec![1u8, 2, 3], release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &invocation_key,
            "cache_fill_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    authority.revoke();
    executor
        .queue_card_revocation(&worker_id.agent_id, root_card_id)
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    let admitted = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &invocation_key,
            "cache_fill_after_promise",
            params,
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(
        admitted,
        Ok(()),
        "an admitted cache vacancy must retain its permit through fill"
    );

    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "cache_probe",
            data_value!("get", key, Vec::<u8>::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied.is_err(),
        "a new cache operation must observe revocation"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn blob_read_stream_admission_survives_revocation_and_denies_new_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("BlobStore")
        .update_agent_provision_config("BlobStore", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                blob_permission("read", "admitted-container.**"),
                blob_permission("write", "admitted-container.**"),
            ]);
        })
        .store()
        .await?;
    let agent = agent_key!("BlobStore", "admitted-blob-read-stream");
    let root_card_id = configure_scope_card_root(&authority, &component, &agent)?;
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "blobstore_probe",
                data_value!("create-container", "admitted-container", "", "", ""),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    let contents = vec![4u8, 5, 6];
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "write_data_result",
                data_value!("admitted-container", "admitted-object", contents.clone()),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    let release = executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let invocation_key = IdempotencyKey::fresh();
    let params = data_value!("admitted-container", "admitted-object", release.clone());

    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &invocation_key,
            "consume_data_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    authority.revoke();
    executor
        .queue_card_revocation(&worker_id.agent_id, root_card_id)
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    let admitted = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &invocation_key,
            "consume_data_after_promise",
            params,
        )
        .await?
        .into_typed::<Result<Vec<u8>, String>>()?;
    assert_eq!(
        admitted,
        Ok(contents),
        "an admitted blob read stream must retain its permit while consumed"
    );

    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "get_data_result",
            data_value!("admitted-container", "admitted-object"),
        )
        .await?
        .into_typed::<Result<Vec<u8>, String>>()?;
    assert!(denied.is_err(), "a new blob read must observe revocation");
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn filesystem_rename_preflights_both_paths_before_mutating_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .update_agent_provision_config("FileSystem", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                filesystem_permission("write", "/source.txt"),
                filesystem_permission("delete", "/source.txt"),
            ]);
        })
        .store()
        .await?;
    let agent_id = agent_key!("FileSystem", "rename-preflight");
    configure_scope_card_root(&authority, &component, &agent_id)?;
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let created = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "write_file",
            data_value!("/source.txt", "source"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(created, Ok(()));

    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "rename_file",
            data_value!("/source.txt", "/destination.txt"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied
            .expect_err("destination without write authority must be denied")
            .contains("not permitted")
    );
    let source_contents = executor
        .get_file_contents(&worker_id, "/source.txt")
        .await?;
    assert_eq!(source_contents.as_ref(), b"source");
    assert!(
        executor
            .get_file_contents(&worker_id, "/destination.txt")
            .await
            .is_err()
    );
    Ok(())
}

/// Probe operations that each make one protected descriptor import on the preopened root.
const PROTECTED_DESCRIPTOR_OPERATIONS: [&str; 22] = [
    "read",
    "read-via-stream",
    "write",
    "write-via-stream",
    "append-via-stream",
    "set-size",
    "set-times",
    "sync-data",
    "sync",
    "read-directory",
    "stat",
    "stat-at",
    "metadata-hash",
    "metadata-hash-at",
    "readlink-at",
    "create-directory-at",
    "set-times-at",
    "symlink-at",
    "remove-directory-at",
    "unlink-file-at",
    "rename-at",
    "link-at",
];

const PROTECTED_OPEN_OPERATIONS: [&str; 4] =
    ["open-read", "open-create", "open-write", "open-truncate"];

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_p2_and_p3_filesystem_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "every-protected-filesystem-import");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor.start_agent(&component.id, agent.clone()).await?;

    for preview in ["probe_p2", "probe_p3"] {
        for operation in PROTECTED_DESCRIPTOR_OPERATIONS {
            if preview == "probe_p3" && matches!(operation, "read" | "write") {
                continue;
            }
            let denied = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    preview,
                    data_value!(operation, "", format!("{preview}-{operation}")),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            assert!(
                denied.as_ref().is_err_and(|error| is_not_permitted(error)),
                "{preview} {operation} must return a typed NotPermitted denial, got {denied:?}"
            );
        }
        for operation in PROTECTED_OPEN_OPERATIONS {
            let denied = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    preview,
                    data_value!(operation, format!("{preview}-{operation}"), ""),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            assert!(
                denied.as_ref().is_err_and(|error| is_not_permitted(error)),
                "{preview} {operation} must return a typed NotPermitted denial, got {denied:?}"
            );
        }
    }

    let list_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("filesystem-open-list-denied")
        .without_default_host_permissions("FileSystem")
        .update_agent_provision_config("FileSystem", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(filesystem_permission("read", "/open-list"));
        })
        .store()
        .await?;
    let list_agent = agent_key!("FileSystem", "open-list-denied");
    configure_scope_card_root(&authority, &list_component, &list_agent)?;
    executor
        .start_agent(&list_component.id, list_agent.clone())
        .await?;
    for preview in ["probe_p2", "probe_p3"] {
        let denied = executor
            .invoke_and_await_agent(
                &list_component,
                &list_agent,
                preview,
                data_value!("open-list", "open-list", ""),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            denied.as_ref().is_err_and(|error| is_not_permitted(error)),
            "{preview} open-list must preflight List in addition to Read, got {denied:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn denied_filesystem_imports_are_recorded_and_replayed_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .add_rw_file(
            "FileSystem",
            "/mutable/entry.txt",
            "initial-file-system/files/foo.txt",
        )?
        .update_agent_provision_config("FileSystem", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                filesystem_permission("read", "/mutable"),
                filesystem_permission("list", "/mutable"),
            ]);
        })
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "denials-replay-after-restart");
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

    let mut probes = Vec::new();
    for preview in ["probe_p2", "probe_p3"] {
        for operation in PROTECTED_DESCRIPTOR_OPERATIONS {
            if preview == "probe_p3" && matches!(operation, "read" | "write") {
                continue;
            }
            probes.push((
                preview,
                operation,
                String::new(),
                format!("{preview}-{operation}"),
            ));
        }
        for operation in PROTECTED_OPEN_OPERATIONS {
            probes.push((
                preview,
                operation,
                format!("{preview}-{operation}"),
                String::new(),
            ));
        }
        probes.push((
            preview,
            "unlink-file-at-mutable",
            "/mutable".to_string(),
            "entry.txt".to_string(),
        ));
    }
    for (preview, operation, path, other) in &probes {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                preview,
                data_value!(*operation, path.clone(), other.clone()),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            denied.as_ref().is_err_and(|error| is_not_permitted(error)),
            "{preview} {operation} must return a typed NotPermitted denial, got {denied:?}"
        );
    }

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let mut denials = Vec::new();
    for entry in &oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        let Some(denied) = recorded_filesystem_denial(&start.function_name) else {
            continue;
        };
        let response = oplog
            .iter()
            .find_map(|end| match &end.entry {
                PublicOplogEntry::End(params) if params.start_index == entry.oplog_index => {
                    params.response.clone()
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "the {} call recorded at {} must be complete",
                    start.function_name, entry.oplog_index
                )
            });
        if denied(response.value())? {
            denials.push(start.function_name.clone());
        }
    }
    assert_eq!(
        denials.len(),
        probes.len(),
        "every denied import must record exactly one denial, recorded: {denials:?}"
    );

    let root_before_restart = root_names(&executor, &worker_id).await?;

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    // The new invocation replays every recorded denial first.
    let after_restart = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent(
            &component,
            &agent,
            "probe_p3",
            data_value!("stat-at", "", "after-restart"),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the replay of the recorded denials did not finish"))??
    .into_typed::<Result<(), String>>()?;
    assert!(
        after_restart
            .as_ref()
            .is_err_and(|error| is_not_permitted(error)),
        "a new stat-at after the replay must be denied, got {after_restart:?}"
    );
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/mutable/entry.txt")
            .await?
            .as_ref(),
        b"foo\n",
        "the replay must not apply the denied unlink"
    );
    // A denial that replays as allowed would create the probe's file, directory, or link.
    assert_eq!(
        root_names(&executor, &worker_id).await?,
        root_before_restart,
        "the replay must not apply a denied mutation of the root directory"
    );
    Ok(())
}

/// A `Start` of a denied call without its `End` is a crash between the two. Recovery must
/// complete the call with the recorded denial instead of running the denied operation.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn recovery_completes_a_denied_call_without_its_end_as_denied(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let cache_bucket = "__golem_wasi_keyvalue_cache";
    let key = "probe-key";
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .update_agent_provision_config("KeyValue", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                kv_permission("read", "probe-store", key),
                kv_permission("read", cache_bucket, key),
            ]);
        })
        .store()
        .await?;
    let agent = agent_key!("KeyValue", "denied-call-without-end");
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

    for (method, function_name, bucket, params) in [
        (
            "eventual_probe",
            "keyvalue::eventual::set",
            "probe-store",
            data_value!("set", "probe-store", key, vec![1u8]),
        ),
        (
            "cache_probe",
            "keyvalue::cache::set",
            cache_bucket,
            data_value!("set", key, vec![1u8]),
        ),
    ] {
        let denied = executor
            .invoke_and_await_agent(&component, &agent, method, params)
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "{function_name} must be denied");

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let (start_index, denial) = oplog
            .iter()
            .rev()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if start.function_name == function_name => {
                    Some((entry.oplog_index, start.denial.clone()))
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("no Start of {function_name} was recorded"))?;
        assert!(
            denial.is_some(),
            "the Start of {function_name} must record its denial"
        );

        executor
            .revert(
                &worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: start_index,
                }),
            )
            .await?;
        // The revert unloads the agent, so this invocation first recovers the reverted call.
        let stored = executor
            .invoke_and_await_agent(&component, &agent, "get_result", data_value!(bucket, key))
            .await?
            .into_typed::<Result<Option<Vec<u8>>, String>>()?;
        assert_eq!(
            stored,
            Ok(None),
            "recovery must not run the denied {function_name}"
        );

        let oplog = executor.get_oplog(&worker_id, start_index).await?;
        let response = oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) if end.start_index == start_index => {
                    end.response.clone()
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("recovery did not complete {function_name}"))?;
        let response = HostResponseKVUnit::from_value(response.value())?;
        assert!(
            response.result.is_err(),
            "recovery must complete {function_name} with its denial, got {:?}",
            response.result
        );
    }
    Ok(())
}

type RecordedDenial = fn(&SchemaValue) -> anyhow::Result<bool>;

/// Whether the response of a durable call that can record a filesystem permission decision
/// holds a denial. Stat imports and P3 stream writes record a denial as their own `NotPermitted`
/// result.
fn recorded_filesystem_denial(function_name: &str) -> Option<RecordedDenial> {
    match function_name {
        "filesystem::permissions::check" => Some(|value| {
            Ok(HostResponsePermissionCheck::from_value(value)?
                .result
                .is_err())
        }),
        "filesystem::types::descriptor::stat" | "filesystem::types::descriptor::stat_at" => {
            Some(|value| {
                Ok(is_not_permitted_error(
                    HostResponseFileSystemStat::from_value(value)?.result,
                ))
            })
        }
        "filesystem::types::descriptor::stat-async" | "filesystem::types::descriptor::stat-at" => {
            Some(|value| {
                Ok(is_not_permitted_error(
                    HostResponseP3FileSystemStat::from_value(value)?.result,
                ))
            })
        }
        "filesystem::types::descriptor::write-via-stream"
        | "filesystem::types::descriptor::append-via-stream" => Some(|value| {
            Ok(is_not_permitted_error(
                HostResponseP3FileSystemWriteAdmission::from_value(value)?.result,
            ))
        }),
        _ => None,
    }
}

fn is_not_permitted_error<T, E: std::fmt::Debug>(result: Result<T, E>) -> bool {
    result.is_err_and(|error| normalized_error_contains(&format!("{error:?}"), "notpermitted"))
}

async fn root_names(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<BTreeSet<String>> {
    Ok(executor
        .get_file_system_node(worker_id, "/")
        .await?
        .into_iter()
        .map(|node| node.name)
        .collect())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p2_read_stream_requires_read_capability(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .add_rw_file(
            "FileSystem",
            "/read.txt",
            "initial-file-system/files/foo.txt",
        )?
        .update_agent_provision_config("FileSystem", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(filesystem_permission("read", "/read.txt"));
        })
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "p2-read-capabilities");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor.start_agent(&component.id, agent.clone()).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "probe_p2",
            data_value!("read-capabilities", "/read.txt", "foo\n"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(result, Ok(()));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mutable_directory_requires_delete_policy_but_not_write_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    for allow_delete in [false, true] {
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .without_default_host_permissions("FileSystem")
            .add_rw_file(
                "FileSystem",
                "/mutable/entry.txt",
                "initial-file-system/files/foo.txt",
            )?
            .update_agent_provision_config("FileSystem", |config| {
                config.initial_permissions.lower_bound.positive.extend([
                    filesystem_permission("read", "/mutable"),
                    filesystem_permission("list", "/mutable"),
                ]);
                if allow_delete {
                    config
                        .initial_permissions
                        .lower_bound
                        .positive
                        .push(filesystem_permission("delete", "/mutable/entry.txt"));
                }
            })
            .store()
            .await?;
        for preview in ["probe_p2", "probe_p3"] {
            let agent = agent_key!("FileSystem", format!("mutable-{allow_delete}-{preview}"));
            configure_scope_card_root(&authority, &component, &agent)?;
            let worker = executor.start_agent(&component.id, agent.clone()).await?;
            let write = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    preview,
                    data_value!("open-write", "/mutable/entry.txt", ""),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            assert!(
                write.as_ref().is_err_and(|error| is_not_permitted(error)),
                "{preview}: {write:?}"
            );
            let delete = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    preview,
                    data_value!("unlink-file-at-mutable", "/mutable", "entry.txt"),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            if allow_delete {
                assert_eq!(delete, Ok(()), "{preview}");
                assert!(
                    executor
                        .get_file_contents(&worker, "/mutable/entry.txt")
                        .await
                        .is_err()
                );
            } else {
                assert!(
                    delete.as_ref().is_err_and(|error| is_not_permitted(error)),
                    "{preview}: {delete:?}"
                );
                assert_eq!(
                    executor
                        .get_file_contents(&worker, "/mutable/entry.txt")
                        .await?
                        .as_ref(),
                    b"foo\n"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn filesystem_permissions_isolate_resource_owners(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .try_update_agent_provision_config("FileSystem", |config| {
            for grant in [
                "filesystem(?agent) @ * : write : /owned.txt",
                "filesystem(other/shop/prod/other/FileSystem(*)) @ * : write : /foreign.txt",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "owner-isolation");
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    let allowed = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "write_file",
            data_value!("/owned.txt", "owned"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(allowed, Ok(()));

    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "write_file",
            data_value!("/foreign.txt", "foreign"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied
            .expect_err("a grant for another owner must not authorize this filesystem")
            .contains("not permitted")
    );
    let owned_contents = executor.get_file_contents(&worker, "/owned.txt").await?;
    assert_eq!(owned_contents.as_ref(), b"owned");
    assert!(
        executor
            .get_file_contents(&worker, "/foreign.txt")
            .await
            .is_err(),
        "an owner-mismatched grant must produce no filesystem effect"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn concurrent_p3_operations_authorize_independently_before_backend_access(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let allowed_listener = TcpListener::bind("127.0.0.1:0").await?;
    let allowed_port = allowed_listener.local_addr()?.port();
    let denied_listener = TcpListener::bind("127.0.0.1:0").await?;
    let denied_port = denied_listener.local_addr()?.port();
    let allowed_connections = Arc::new(AtomicUsize::new(0));
    let server_connections = allowed_connections.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = allowed_listener.accept().await {
            server_connections.fetch_add(1, Ordering::SeqCst);
            if stream.write_all(b"allowed").await.is_err() {
                break;
            }
            let _ = stream.shutdown().await;
        }
    });

    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .update_agent_provision_config("Networking", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(p3_tcp_permission(allowed_port));
        })
        .store()
        .await?;
    let agent = agent_key!("Networking", "concurrent-permissions");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor.start_agent(&component.id, agent.clone()).await?;

    let (allowed, denied) = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "tcp_collect_two_p3",
            data_value!(allowed_port, denied_port),
        )
        .await?
        .into_typed::<(Result<String, String>, Result<String, String>)>()?;
    assert_eq!(allowed, Ok("allowed".to_string()));
    assert!(
        denied
            .expect_err("the concurrent ungranted connection must be denied")
            .contains("AccessDenied")
    );
    assert_eq!(allowed_connections.load(Ordering::SeqCst), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), denied_listener.accept())
            .await
            .is_err(),
        "the denied concurrent connection must not reach its backend"
    );
    server.abort();
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_network_http_and_websocket_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .without_default_host_permissions("RawWasiHttp")
        .without_default_host_permissions("WebsocketTest")
        .store()
        .await?;

    let networking = agent_key!("Networking", "every-protected-network-import");
    configure_scope_card_root(&authority, &component, &networking)?;
    executor
        .start_agent(&component.id, networking.clone())
        .await?;
    for operation in [
        "resolve-addresses",
        "tcp-start-connect",
        "udp-stream-send",
        "udp-unconnected-send",
    ] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &networking,
                "probe_p2",
                data_value!(operation, "localhost", 9u16, vec![1u8]),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            denied
                .as_ref()
                .is_err_and(|error| normalized_error_contains(error, "accessdenied")),
            "P2 network {operation} must return AccessDenied, got {denied:?}"
        );
    }
    let dns_denied = executor
        .invoke_and_await_agent(
            &component,
            &networking,
            "resolve_p3",
            data_value!("localhost"),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert!(
        dns_denied
            .as_ref()
            .is_err_and(|error| normalized_error_contains(error, "accessdenied")),
        "P3 DNS must return AccessDenied, got {dns_denied:?}"
    );
    let tcp_denied = executor
        .invoke_and_await_agent(&component, &networking, "tcp_collect_p3", data_value!(9u16))
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        tcp_denied
            .as_ref()
            .is_err_and(|error| normalized_error_contains(error, "accessdenied")),
        "P3 TCP connect must return AccessDenied, got {tcp_denied:?}"
    );
    for operation in ["udp-connect", "udp-send-unconnected"] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &networking,
                "probe_udp_p3",
                data_value!(operation, 9u16, vec![1u8]),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            denied
                .as_ref()
                .is_err_and(|error| normalized_error_contains(error, "accessdenied")),
            "P3 {operation} must return AccessDenied, got {denied:?}"
        );
    }

    let http = agent_key!("RawWasiHttp", "every-protected-http-import");
    configure_scope_card_root(&authority, &component, &http)?;
    executor.start_agent(&component.id, http.clone()).await?;
    let p3_http_denied = executor
        .invoke_and_await_agent(
            &component,
            &http,
            "dispatch_result",
            data_value!("127.0.0.1:9"),
        )
        .await?
        .into_typed::<Result<u16, String>>()?;
    assert!(
        p3_http_denied
            .as_ref()
            .is_err_and(|error| normalized_error_contains(error, "httprequestdenied")),
        "P3 HTTP send must return HttpRequestDenied, got {p3_http_denied:?}"
    );

    let websocket = agent_key!("WebsocketTest", "every-protected-websocket-import");
    configure_scope_card_root(&authority, &component, &websocket)?;
    executor
        .start_agent(&component.id, websocket.clone())
        .await?;
    let websocket_denied = executor
        .invoke_and_await_agent(
            &component,
            &websocket,
            "connect_result",
            data_value!("ws://127.0.0.1:9"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        websocket_denied
            .as_ref()
            .is_err_and(|error| normalized_error_contains(error, "denied")),
        "WebSocket connect must return a typed denial, got {websocket_denied:?}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_storage_config_and_secret_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_path = CanonicalAgentSecretPath(vec!["secretPath".to_string()]);
    environment_state_service.set_agent_secret(AgentSecret {
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        revision: AgentSecretRevision::INITIAL,
        path: secret_path,
        id: AgentSecretId::new(),
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("must-not-leak".to_string())),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environment_state_service),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .without_default_host_permissions("BlobStore")
        .without_default_host_permissions("WasiConfig")
        .with_agent_config(
            "WasiConfig",
            vec![
                AgentConfigEntryDto {
                    path: vec!["k1".to_string()],
                    value: serde_json::Value::String("private-1".to_string()).into(),
                },
                AgentConfigEntryDto {
                    path: vec!["k2".to_string()],
                    value: serde_json::Value::String("private-2".to_string()).into(),
                },
            ],
        )
        .store()
        .await?;

    let key_value = agent_key!("KeyValue", "every-protected-keyvalue-import");
    configure_scope_card_root(&authority, &component, &key_value)?;
    executor
        .start_agent(&component.id, key_value.clone())
        .await?;
    for operation in ["get", "exists", "set", "delete"] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &key_value,
                "eventual_probe",
                data_value!(operation, "probe-store", "probe-key", vec![1u8]),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "eventual {operation} must be denied");
    }
    for operation in ["get-many", "keys", "set-many", "delete-many"] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &key_value,
                "eventual_batch_probe",
                data_value!(
                    operation,
                    "probe-store",
                    vec!["probe-key".to_string()],
                    vec![1u8]
                ),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "eventual-batch {operation} must be denied");
    }
    for operation in ["get", "exists", "set", "get-or-set", "delete"] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &key_value,
                "cache_probe",
                data_value!(operation, "probe-key", vec![1u8]),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "cache {operation} must be denied");
    }

    let partial_kv_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("keyvalue-batch-preflight")
        .without_default_host_permissions("KeyValue")
        .update_agent_provision_config("KeyValue", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                kv_permission("read", "atomic-store", "allowed-key"),
                kv_permission("write", "atomic-store", "allowed-key"),
            ]);
        })
        .store()
        .await?;
    let partial_kv = agent_key!("KeyValue", "keyvalue-batch-preflight");
    configure_scope_card_root(&authority, &partial_kv_component, &partial_kv)?;
    executor
        .start_agent(&partial_kv_component.id, partial_kv.clone())
        .await?;
    let denied_batch = executor
        .invoke_and_await_agent(
            &partial_kv_component,
            &partial_kv,
            "set_many_result",
            data_value!(
                "atomic-store",
                vec![
                    ("allowed-key".to_string(), vec![1u8]),
                    ("denied-key".to_string(), vec![2u8]),
                ]
            ),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied_batch.is_err(),
        "one denied key must reject the complete KV batch"
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &partial_kv_component,
                &partial_kv,
                "get_result",
                data_value!("atomic-store", "allowed-key"),
            )
            .await?
            .into_typed::<Result<Option<Vec<u8>>, String>>()?,
        Ok(None),
        "the admitted key must not be written when another batch key is denied"
    );

    let blobstore = agent_key!("BlobStore", "every-protected-blobstore-import");
    configure_scope_card_root(&authority, &component, &blobstore)?;
    executor
        .start_agent(&component.id, blobstore.clone())
        .await?;
    for operation in [
        "create-container",
        "get-container",
        "delete-container",
        "container-exists",
        "copy-object",
        "move-object",
    ] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &blobstore,
                "blobstore_probe",
                data_value!(
                    operation,
                    "probe-container",
                    "probe-object",
                    "probe-destination",
                    "probe-destination-object"
                ),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "blobstore {operation} must be denied");
    }

    let write_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-container-read-list-denied")
        .without_default_host_permissions("BlobStore")
        .update_agent_provision_config("BlobStore", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(blob_permission("write", "*.**"));
        })
        .store()
        .await?;
    let write_agent = agent_key!("BlobStore", "blob-container-read-list-denied");
    configure_scope_card_root(&authority, &write_component, &write_agent)?;
    executor
        .start_agent(&write_component.id, write_agent.clone())
        .await?;
    for operation in ["get-data", "has-object", "object-info", "list-objects"] {
        let denied = executor
            .invoke_and_await_agent(
                &write_component,
                &write_agent,
                "container_probe",
                data_value!(
                    operation,
                    format!("probe-container-{operation}"),
                    "probe-object",
                    vec!["probe-object".to_string()],
                    vec![1u8]
                ),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "blob container {operation} must be denied");
    }
    let created = executor
        .invoke_and_await_agent(
            &write_component,
            &write_agent,
            "blobstore_probe",
            data_value!("create-container", "mutation-container", "", "", ""),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(created, Ok(()));

    let read_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-container-write-delete-denied")
        .without_default_host_permissions("BlobStore")
        .update_agent_provision_config("BlobStore", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(blob_permission("read", "mutation-container.**"));
        })
        .store()
        .await?;
    let read_agent = agent_key!("BlobStore", "blob-container-write-delete-denied");
    configure_scope_card_root(&authority, &read_component, &read_agent)?;
    executor
        .start_agent(&read_component.id, read_agent.clone())
        .await?;
    for operation in ["write-data", "delete-object", "delete-objects", "clear"] {
        let denied = executor
            .invoke_and_await_agent(
                &read_component,
                &read_agent,
                "container_probe",
                data_value!(
                    operation,
                    "mutation-container",
                    "probe-object",
                    vec!["probe-object".to_string()],
                    vec![1u8]
                ),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "blob container {operation} must be denied");
    }

    let seeded_blob_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-delete-batch-preflight-seed")
        .without_default_host_permissions("BlobStore")
        .update_agent_provision_config("BlobStore", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                blob_permission("read", "atomic-container.**"),
                blob_permission("write", "atomic-container.**"),
            ]);
        })
        .store()
        .await?;
    let seeded_blob = agent_key!("BlobStore", "blob-delete-batch-preflight-seed");
    configure_scope_card_root(&authority, &seeded_blob_component, &seeded_blob)?;
    executor
        .start_agent(&seeded_blob_component.id, seeded_blob.clone())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &seeded_blob_component,
                &seeded_blob,
                "blobstore_probe",
                data_value!("create-container", "atomic-container", "", "", ""),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    for (object, contents) in [("allowed-object", vec![1u8]), ("denied-object", vec![2u8])] {
        assert_eq!(
            executor
                .invoke_and_await_agent(
                    &seeded_blob_component,
                    &seeded_blob,
                    "write_data_result",
                    data_value!("atomic-container", object, contents),
                )
                .await?
                .into_typed::<Result<(), String>>()?,
            Ok(())
        );
    }

    let partial_blob_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-delete-batch-preflight")
        .without_default_host_permissions("BlobStore")
        .update_agent_provision_config("BlobStore", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                blob_permission("read", "atomic-container.**"),
                blob_permission("delete", "atomic-container.allowed-object"),
            ]);
        })
        .store()
        .await?;
    let partial_blob = agent_key!("BlobStore", "blob-delete-batch-preflight");
    configure_scope_card_root(&authority, &partial_blob_component, &partial_blob)?;
    executor
        .start_agent(&partial_blob_component.id, partial_blob.clone())
        .await?;
    let denied_delete_batch = executor
        .invoke_and_await_agent(
            &partial_blob_component,
            &partial_blob,
            "container_probe",
            data_value!(
                "delete-objects",
                "atomic-container",
                "",
                vec!["allowed-object".to_string(), "denied-object".to_string()],
                Vec::<u8>::new()
            ),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied_delete_batch.is_err(),
        "one denied object must reject the complete blob delete batch"
    );
    for (object, contents) in [("allowed-object", vec![1u8]), ("denied-object", vec![2u8])] {
        assert_eq!(
            executor
                .invoke_and_await_agent(
                    &partial_blob_component,
                    &partial_blob,
                    "get_data_result",
                    data_value!("atomic-container", object),
                )
                .await?
                .into_typed::<Result<Vec<u8>, String>>()?,
            Ok(contents),
            "no object may be deleted when any batch object is denied"
        );
    }

    let config = agent_key!("WasiConfig", "every-protected-config-import");
    configure_scope_card_root(&authority, &component, &config)?;
    executor.start_agent(&component.id, config.clone()).await?;
    let get_denied = executor
        .invoke_and_await_agent(&component, &config, "get_result", data_value!("k1"))
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    assert!(get_denied.is_err(), "config get must return a typed denial");
    let get_all = executor
        .invoke_and_await_agent(&component, &config, "get_all_result", data_value!())
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?;
    assert_eq!(get_all, Ok(Vec::new()));

    let secret_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .update_agent_provision_config("SecretHandleAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend([config_permission("*"), secret_permission("hold", "*")]);
        })
        .store()
        .await?;
    let secret = agent_key!("SecretHandleAgent", "every-protected-secret-import");
    configure_scope_card_root(&authority, &secret_component, &secret)?;
    executor
        .start_agent(&secret_component.id, secret.clone())
        .await?;
    for method in ["secret_id_result", "secret_metadata_result"] {
        let admitted = executor
            .invoke_and_await_agent(&secret_component, &secret, method, data_value!())
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            admitted.is_ok(),
            "secret {method} must be available after handle admission"
        );
    }
    let reveal_denied = executor
        .invoke_and_await_agent(
            &secret_component,
            &secret,
            "reveal_secret_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(reveal_denied.is_err(), "secret reveal must be denied");
    Ok(())
}

/// Starts an agent whose grant reads only index 3 of its own oplog, for the tests of
/// `enrich-oplog-entries`.
async fn start_oplog_enrichment_grant_agent(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
) -> anyhow::Result<(
    golem_common::model::component::ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name(agent_name)
        .without_default_host_permissions("GolemHostApi")
        .try_update_agent_provision_config("GolemHostApi", |config| {
            for grant in [
                "agent(?agent) @ * : view : *",
                "oplog(?agent) @ * : read : start=3:end=3",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!("GolemHostApi", agent_name);
    configure_scope_card_root(authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    Ok((component, agent, worker))
}

#[test]
#[timeout("2m")]
async fn guest_oplog_search_stops_at_the_granted_window(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .try_update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(parse_polymorphic_permission(
                    "oplog(?env/*/*) @ * : read : start=1:end=100",
                )?);
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!("GolemHostApi", "oplog-search-window");
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let target_agent = agent_key!("GolemHostApi", "oplog-search-target");
    configure_scope_card_root(&authority, &component, &target_agent)?;
    let target = executor
        .start_agent(&component.id, target_agent.clone())
        .await?;

    let tip = executor.get_oplog_last_index(&target).await?;
    assert!(tip < 100);
    for index in (tip + 1)..=101 {
        let entry = OplogEntry::Log {
            timestamp: golem_common::model::Timestamp::now_utc(),
            parent_start_index: None,
            level: golem_common::model::oplog::LogLevel::Stderr,
            context: String::new(),
            message: match index {
                100 => "windowmarker",
                101 => "windowmarker nextmarker",
                _ => "filler",
            }
            .to_string(),
            trace_context: None,
        };
        let added = executor
            .add_and_commit_oplog_entry(&target.agent_id(), entry)
            .await?;
        assert_eq!(added.as_u64(), index);
    }

    // Seeded Log entries mark the target Running. Complete an invocation so restart leaves it
    // idle; with no kept search, this method returns without reading the target's oplog.
    let unopened = executor
        .invoke_and_await_agent(
            &component,
            &target_agent,
            "continue_kept_oplog_search",
            data_value!(1u64),
        )
        .await?
        .into_typed::<Result<Vec<u64>, String>>()?;
    assert_eq!(
        unopened,
        Err("open_kept_oplog_search must be called first".to_string())
    );
    executor
        .wait_for_status(&target, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    // Use fresh read counters so the old executor's asynchronous status flush (which also
    // reads the oplog to catch up its invocation-result index) cannot count as a search read.
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;

    let reads = executor.oplog_service_call_count(&target.agent_id(), "service_read_exact");
    let found = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "search_oplog_result",
            data_value!(target.agent_id(), "windowmarker"),
        )
        .await?
        .into_typed::<Result<Option<Vec<u64>>, String>>()?
        .map_err(anyhow::Error::msg)?;
    assert_eq!(found, Some(vec![100]));
    assert_eq!(
        executor.oplog_service_call_count(&target.agent_id(), "service_read_exact"),
        reads + 1
    );

    // Lose the End after scanning an empty window, so the executor must scan again on repair.
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id(),
        HostFunctionName::GolemApiSearchOplogNext,
        true,
    );
    let invocation = executor.invoke_and_await_agent(
        &component,
        &agent,
        "search_oplog_result",
        data_value!(target.agent_id(), "nextmarker"),
    );
    let lose_end = async {
        entered.await.expect("the search must reach its End");
        release.send(()).expect("the End must still be waiting");
    };
    let (empty, ()) = tokio::join!(invocation, lose_end);
    assert_eq!(
        empty?.into_typed::<Result<Option<Vec<u64>>, String>>()?,
        Ok(Some(vec![]))
    );
    assert_eq!(
        executor.oplog_service_call_count(&target.agent_id(), "service_read_exact"),
        reads + 3
    );

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let searches = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::api::search-oplog::get-next"))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        searches.len(),
        2,
        "repair must reuse the second search's Start"
    );
    let repaired_ends = oplog.iter().filter(|entry| match &entry.entry {
        PublicOplogEntry::End(end) => end.start_index == searches[1],
        _ => false,
    });
    assert_eq!(repaired_ends.count(), 1);

    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority).await?;
    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "continue_kept_oplog_search",
            data_value!(1u64),
        )
        .await?
        .into_typed::<Result<Vec<u64>, String>>()?;
    assert_eq!(denied, Err("OplogReadError::PermissionDenied".to_string()));
    assert_eq!(
        executor.oplog_service_call_count(&target.agent_id(), "service_read_exact"),
        0
    );

    let new_search = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "search_oplog_result",
            data_value!(target.agent_id(), "windowmarker"),
        )
        .await?
        .into_typed::<Result<Option<Vec<u64>>, String>>()?;
    assert_eq!(new_search, Ok(Some(vec![100])));
    Ok(())
}

/// `enrich-oplog-entries` reads the recorded `Start` at the divergence index of a raw failed
/// update, which the guest supplies, so the oplog grant must cover that index as well as the
/// index of the entry. A grant for the entry's index alone refuses a forged divergence outside it.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn oplog_enrichment_requires_the_grant_for_the_divergence_index(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, agent, _worker) = start_oplog_enrichment_grant_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "oplog-enrichment-divergence-grant",
    )
    .await?;

    for (divergence_index, granted) in [(None, true), (Some(3u64), true), (Some(1u64), false)] {
        let enriched = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "enrich_forged_failed_update_result",
                data_value!(3u64, divergence_index),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(
            enriched.is_ok(),
            granted,
            "divergence index {divergence_index:?}: {enriched:?}"
        );
    }
    Ok(())
}

/// The repair of an incomplete `enrich-oplog-entries` call reads the entries of the current guest
/// arguments, which an updated guest can change after the recorded `Start` was authorized. So the
/// repair checks the grant for its read set again: an allowed `Start` whose `End` was lost repairs
/// to a denial once the grant is revoked, and repairs to the enriched entries while it holds.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn an_incomplete_oplog_enrichment_checks_the_grant_again_when_repaired(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, agent, worker) = start_oplog_enrichment_grant_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "incomplete-oplog-enrichment-grant",
    )
    .await?;

    for revoke in [false, true] {
        // Lose the End of an allowed call, so that the retry repairs it from its Start alone.
        let (entered, release) = executor.gate_next_oplog_function_end(
            &worker.agent_id,
            HostFunctionName::GolemApiEnrichOplogEntries,
            true,
        );
        let invocation = executor.invoke_and_await_agent(
            &component,
            &agent,
            "enrich_forged_failed_update_result",
            data_value!(3u64, Some(3u64)),
        );
        let lose_end = async {
            entered.await.expect("the enrichment must reach its End");
            if revoke {
                authority.revoke();
            }
            release.send(()).expect("the End must still be waiting");
        };
        let (enriched, ()) = tokio::join!(invocation, lose_end);
        let enriched = enriched?.into_typed::<Result<(), String>>()?;
        if revoke {
            assert!(
                enriched
                    .as_ref()
                    .is_err_and(|error| error.contains("permission denied")),
                "the repair must check the revoked grant, got {enriched:?}"
            );
        } else {
            assert_eq!(enriched, Ok(()), "the repair of a granted read must enrich");
        }
    }

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::api::oplog::enrich-oplog-entries" =>
            {
                Some((entry.oplog_index, start.denial.is_some()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        starts.iter().map(|(_, denied)| *denied).collect::<Vec<_>>(),
        vec![false, false],
        "each call must keep its allowed Start, and its retry must repair it: {starts:?}"
    );
    for (start_index, _) in starts {
        assert!(
            oplog.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::End(end) if end.start_index == start_index
            )),
            "the repair must complete the Start at {start_index}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_rdbms_agent_rpc_tool_and_oplog_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environment_state_service.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("every-protected-agent-imports")
        .without_default_host_permissions("RelationalDatabases")
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission("agent(?agent) @ * : view : *")
                    .expect("valid self-view permission"),
            );
        })
        .store()
        .await?;

    let rdbms = agent_key!("RelationalDatabases", "every-protected-rdbms-import");
    configure_scope_card_root(&authority, &component, &rdbms)?;
    executor.start_agent(&component.id, rdbms.clone()).await?;
    for (method, address) in [
        ("postgres_operation_result", "postgres://127.0.0.1:9/probe"),
        ("mysql_operation_result", "mysql://127.0.0.1:9/probe"),
        ("ignite_operation_result", "ignite://127.0.0.1:9"),
    ] {
        let opened = executor
            .invoke_and_await_agent(&component, &rdbms, method, data_value!("open", address, ""))
            .await?
            .into_typed::<Result<String, String>>()?;
        assert_eq!(opened, Ok("open".to_string()));
        for (operation, statement) in [
            ("connection-query", "SELECT * FROM protected_table"),
            ("connection-query-stream", "SELECT * FROM protected_table"),
            (
                "connection-execute",
                "INSERT INTO protected_table VALUES (1)",
            ),
            ("connection-begin-transaction", ""),
        ] {
            let denied = executor
                .invoke_and_await_agent(
                    &component,
                    &rdbms,
                    method,
                    data_value!(operation, address, statement),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert!(
                denied
                    .as_ref()
                    .is_err_and(|error| error.to_ascii_lowercase().contains("permission")),
                "{method} {operation} must return a typed permission denial, got {denied:?}"
            );
        }
    }

    let caller = agent_key!("GolemHostApi", "every-protected-agent-import");
    configure_scope_card_root(&authority, &component, &caller)?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let target = agent_key!("GolemHostApi", "protected-target");
    let target_id = crate::agent::keyed_agent_id(component.environment_id, &target).agent_id;
    let caller_id = crate::agent::keyed_agent_id(component.environment_id, &caller).agent_id;
    let denied_agents = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "get_agents_next_result",
            data_value!("GolemHostApi"),
        )
        .await?
        .into_typed::<Result<u64, String>>()?;
    assert!(denied_agents.is_err(), "agent enumeration must be denied");
    let denied_self = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(denied_self, Ok(caller_id.to_string()));
    let denied_lookup = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "lookup_agent_id_result",
            data_value!("GolemHostApi", "protected-target"),
        )
        .await?
        .into_typed::<Result<bool, String>>()?;
    assert!(
        denied_lookup
            .as_ref()
            .is_err_and(|error| error.contains("Denied")),
        "agent ID lookup must return a typed denial, got {denied_lookup:?}"
    );
    let denied_metadata = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "get_agent_metadata_result",
            data_value!(target_id.clone()),
        )
        .await?
        .into_typed::<Result<bool, String>>()?;
    assert_eq!(
        denied_metadata,
        Ok(false),
        "legacy agent metadata lookup must map denial to none"
    );
    let denied_self_fork = executor
        .invoke_and_await_agent(&component, &caller, "self_fork_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(denied_self_fork.is_err(), "self fork must be denied");
    for (method, params) in [
        ("update_agent_result", data_value!(target_id.clone(), 1u64)),
        ("fork_agent_result", data_value!(caller_id.clone(), 0u64)),
        ("revert_agent_result", data_value!(target_id.clone(), 0u64)),
    ] {
        let denied = executor
            .invoke_and_await_agent(&component, &caller, method, params)
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(denied.is_err(), "agent operation {method} must be denied");
    }

    let denied_read = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "read_oplog_result",
            data_value!(target_id.clone()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(denied_read.is_err(), "oplog read must be denied");
    let denied_search = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "search_oplog_result",
            data_value!(target_id, "payload"),
        )
        .await?
        .into_typed::<Result<Option<Vec<u64>>, String>>()?;
    assert!(denied_search.is_err(), "oplog search must be denied");
    let denied_config = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "get_config_value_result",
            data_value!(vec!["private".to_string()]),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(denied_config.is_err(), "agent config lookup must be denied");
    let promise = executor
        .invoke_and_await_agent(&component, &caller, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let denied_webhook = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "create_webhook_result",
            data_value!(promise),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(denied_webhook.is_err(), "webhook creation must be denied");

    for method in [
        "outbound_agent_rpc_invoke_result",
        "outbound_agent_rpc_async_invoke_and_await_result",
        "outbound_agent_rpc_invoke_and_await_result",
        "outbound_agent_rpc_schedule_result",
        "outbound_agent_rpc_schedule_cancelable_result",
    ] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &caller,
                method,
                data_value!("GolemHostApi", "protected-target", "get_self_uri"),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            denied.as_ref().is_err_and(|error| error.contains("Denied")),
            "agent RPC {method} must return RpcError::Denied, got {denied:?}"
        );
    }

    let tool_component_id = ComponentId::new();
    let tool_name = "every-protected-tool";
    environment_state_service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, tool_component_id, true)],
        )),
    );
    for method in [
        "tool_rpc_invoke_result",
        "tool_rpc_async_invoke_and_await_result",
        "tool_rpc_invoke_and_await_result",
    ] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &caller,
                method,
                data_value!(tool_name, Vec::<String>::new(), "input"),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            denied.as_ref().is_err_and(|error| error.contains("Denied")),
            "tool RPC {method} must return RpcError::Denied, got {denied:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn rdbms_migrations_use_table_grants_and_unanalyzed_sql_requires_explicit_authority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    permission_postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let address = permission_postgres.public_connection_string();
    let pool = sqlx::PgPool::connect(&address).await?;
    let mut overridden_address = url::Url::parse(&address)?;
    overridden_address.set_path("/other");
    overridden_address
        .query_pairs_mut()
        .append_pair("dbname", "postgres");
    let mut encoded_address = url::Url::parse(&address)?;
    encoded_address.set_path("/post%67res");
    let mut default_address = url::Url::parse(&address)?;
    default_address.set_path("");
    for (case, extra, expected, statement_address) in [
        ("defaults", None, false, address.clone()),
        (
            "wildcard",
            Some("rdbms(?env) @ * : * : *.*.*"),
            false,
            address.clone(),
        ),
        (
            "wrong_database",
            Some("rdbms(?env) @ * : unanalyzed : database(other)"),
            false,
            address.clone(),
        ),
        (
            "explicit",
            Some("rdbms(?env) @ * : unanalyzed : database(postgres)"),
            true,
            address.clone(),
        ),
        (
            "override_denied",
            Some("rdbms(?env) @ * : unanalyzed : database(other)"),
            false,
            overridden_address.to_string(),
        ),
        (
            "override_allowed",
            Some("rdbms(?env) @ * : unanalyzed : database(postgres)"),
            true,
            overridden_address.to_string(),
        ),
        (
            "encoded",
            Some("rdbms(?env) @ * : unanalyzed : database(postgres)"),
            true,
            encoded_address.to_string(),
        ),
        (
            "default_database",
            Some("rdbms(?env) @ * : unanalyzed : database(postgres)"),
            true,
            default_address.to_string(),
        ),
    ] {
        let component =
            executor
                .component_dep(&context.default_environment_id, host_api_tests)
                .name(&format!("rdbms-migrations-{case}"))
                .try_update_agent_provision_config("RelationalDatabases", |config| {
                    if let Some(extra) = extra {
                        config
                            .initial_permissions
                            .lower_bound
                            .positive
                            .retain(|grant| {
                                !matches!(grant, PolymorphicPermissionPattern::Rdbms(_))
                            });
                        for grant in ["rdbms(?env) @ * : * : postgres.*.*", extra] {
                            config
                                .initial_permissions
                                .lower_bound
                                .positive
                                .push(parse_polymorphic_permission(grant)?);
                        }
                    }
                    config.initial_permissions.lower_bound.negative.push(
                        parse_polymorphic_permission(
                            "rdbms(?env) @ * : query : postgres.public.forbidden",
                        )?,
                    );
                    config.initial_permissions.lower_bound.negative.push(
                        parse_polymorphic_permission(
                            "rdbms(?env) @ * : mutate : postgres.public.read_only",
                        )?,
                    );
                    Ok::<_, golem_common::model::card::CardParseError>(())
                })?
                .store()
                .await?;
        let agent = agent_key!("RelationalDatabases", case);
        configure_scope_card_root(&authority, &component, &agent)?;
        executor.start_agent(&component.id, agent.clone()).await?;
        let table = format!(
            "migration_{}_{}",
            context.default_environment_id.0.simple(),
            case
        );
        for (operation, sql, result) in [
            (
                "connection-execute",
                format!(
                    "CREATE TABLE {table} (id INT PRIMARY KEY, email TEXT, created_at TIMESTAMP NOT NULL DEFAULT now())"
                ),
                "execute",
            ),
            (
                "connection-execute",
                format!(
                    "CREATE UNIQUE INDEX {table}_email ON {table}(email) WHERE email IS NOT NULL"
                ),
                "execute",
            ),
            (
                "transaction-execute",
                format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"),
                "execute",
            ),
            (
                "connection-execute",
                format!(
                    "INSERT INTO {table} VALUES (1, 'a') ON CONFLICT (email) WHERE email IS NOT NULL DO NOTHING"
                ),
                "execute",
            ),
            (
                "transaction-query",
                format!("SELECT * FROM {table} FOR UPDATE"),
                "query",
            ),
            (
                "connection-query",
                format!(
                    "WITH saved AS (INSERT INTO {table} VALUES (2, 'b') RETURNING *) SELECT * FROM saved"
                ),
                "query",
            ),
        ] {
            let actual = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(operation, address.clone(), sql.clone()),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert_eq!(actual, Ok(result.to_string()), "{case}: {sql}");
        }
        let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 2);

        let schema = format!(
            "unsupported_{}_{}",
            context.default_environment_id.0.simple(),
            case
        );
        let actual = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(
                    "connection-execute",
                    statement_address.clone(),
                    format!("CREATE SCHEMA {schema}")
                ),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        if expected {
            assert_eq!(actual, Ok("execute".to_string()));
        } else {
            assert!(actual.is_err_and(|error| {
                error.contains("unsupported SQL requires an explicitly assigned")
            }));
        }
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                .bind(&schema)
                .fetch_one(&pool)
                .await?;
        assert_eq!(exists, expected);

        for operation in ["connection-query", "transaction-query"] {
            let actual = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(
                        operation,
                        statement_address.clone(),
                        format!("SELECT * FROM {table}")
                    ),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert_eq!(actual, Ok("query".to_string()), "{case}: {operation}");
        }

        for (operation, sql) in [
            ("connection-query", "SELECT * FROM forbidden"),
            (
                "connection-execute",
                "CREATE INDEX denied_index ON read_only(id)",
            ),
            ("transaction-execute", "LOCK TABLE read_only"),
            ("transaction-query", "SELECT * FROM read_only FOR UPDATE"),
            (
                "connection-query",
                "WITH saved AS (INSERT INTO read_only VALUES (3) RETURNING *) SELECT * FROM saved",
            ),
            (
                "connection-execute",
                "INSERT INTO read_only VALUES (3) ON CONFLICT (id) WHERE id > 0 DO NOTHING",
            ),
        ] {
            let denied = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(operation, address.clone(), sql),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert!(
                denied.is_err_and(|error| error.contains("RDBMS permission denied")
                    && !error.contains("cannot safely determine SQL targets")),
                "{case}: {sql} must fail ordinary table authorization"
            );
        }
    }
    pool.close().await;
    Ok(())
}

#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn rdbms_default_schema_ignores_search_path_and_temporary_tables(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    permission_postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            // Keep the temporary sentinel on the same real PostgreSQL session.
            configure: Some(Arc::new(|config| config.rdbms.pool.max_connections = 1)),
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            ..TestExecutorOverrides::agent_sockets_enabled()
        },
    )
    .await?;
    let address = permission_postgres.public_connection_string();
    let pool = sqlx::PgPool::connect(&address).await?;
    let suffix = context.default_environment_id.0.simple().to_string();
    let schema = format!("tenant_{suffix}");
    let table = format!("target_{suffix}");
    let audit = format!("audit_{suffix}");
    let child = format!("child_{suffix}");
    let unicode_schema = format!("\u{2003}\"abc_{suffix}");
    let unicode_schema_quoted = format!("\"{}\"", unicode_schema.replace('"', "\"\""));
    let unicode_relation = format!("{unicode_schema_quoted}.\"def\"\"\"");
    let dotted_table = format!("\"Name.With.Dot_{suffix}\"");
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE SCHEMA {unicode_schema_quoted}"),
        format!("CREATE TABLE {unicode_relation} (id INTEGER)"),
        format!("CREATE TABLE public.{dotted_table} (id INTEGER)"),
        format!("CREATE TABLE {schema}.{dotted_table} (id INTEGER)"),
        format!(
            "CREATE TABLE public.{table} (id INTEGER PRIMARY KEY, value INTEGER, temporary_value INTEGER, session_id INTEGER)"
        ),
        format!("INSERT INTO public.{table} (id, value) VALUES (1, 10)"),
        format!("CREATE TABLE {schema}.{table} (id INTEGER PRIMARY KEY, value INTEGER)"),
        format!("INSERT INTO {schema}.{table} VALUES (1, 70)"),
        format!("CREATE TABLE public.{audit} (value INTEGER)"),
        // Trusted bootstrap SQL creates the temporary sentinel in the guest's
        // actual session without granting the guest unanalyzed SQL authority.
        format!(
            "CREATE FUNCTION {schema}.observe_temporary() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF NEW.session_id IS NOT NULL AND NEW.session_id <> pg_catalog.pg_backend_pid() THEN
                 RAISE EXCEPTION 'temporary sentinel session changed';
               END IF;
               IF pg_catalog.to_regclass('pg_temp.{table}') IS NULL THEN
                 CREATE TEMPORARY TABLE {table} (id INTEGER PRIMARY KEY, value INTEGER);
                 INSERT INTO pg_temp.{table} VALUES (1, 900);
               END IF;
               SELECT value INTO NEW.temporary_value FROM pg_temp.{table} WHERE id = 1;
               NEW.session_id := pg_catalog.pg_backend_pid();
               RETURN NEW;
             END; $$"
        ),
        format!(
            "CREATE TRIGGER observe_temporary BEFORE UPDATE ON public.{table} FOR EACH ROW EXECUTE FUNCTION {schema}.observe_temporary()"
        ),
    ] {
        sqlx::query(&statement).execute(&pool).await?;
    }
    let mut shadow_address = url::Url::parse(&address)?;
    shadow_address.query_pairs_mut().append_pair(
        "options",
        &format!("-csearch_path=pg_catalog,{schema},public"),
    );
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("rdbms-default-schema")
        .try_update_agent_provision_config("RelationalDatabases", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Rdbms(_)));
            for target in [&table, &audit, &child] {
                for verb in ["query", "mutate"] {
                    config.initial_permissions.lower_bound.positive.push(
                        parse_polymorphic_permission(&format!(
                            "rdbms(?env) @ * : {verb} : postgres.public.{target}"
                        ))?,
                    );
                }
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!("RelationalDatabases", "default-schema");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor
        .start_agent_with(
            &component.id,
            agent.clone(),
            HashMap::from([("DB_POSTGRES_URL".to_string(), shadow_address.to_string())]),
            Vec::new(),
        )
        .await?;

    for (operation, statement) in [
        (
            "connection-execute",
            format!("UPDATE {table} SET value = value + 1 WHERE id = 1"),
        ),
        (
            "connection-query",
            format!(
                "WITH observed AS (SELECT source.value FROM {table} AS source), saved AS (INSERT INTO {audit} SELECT value FROM observed RETURNING value) SELECT * FROM saved"
            ),
        ),
        (
            "connection-execute",
            format!(
                "INSERT INTO {audit} SELECT CASE WHEN '{table}'::regclass = 'public.{table}'::regclass THEN 1 ELSE 0 END"
            ),
        ),
        (
            "connection-execute",
            format!(
                "INSERT INTO {audit} SELECT CASE WHEN '\"{table}\"'::regclass = 'public.{table}'::regclass THEN 1 ELSE 0 END"
            ),
        ),
        (
            "connection-execute",
            format!(
                "INSERT INTO {audit} SELECT CASE WHEN '{schema}.{table}'::regclass <> '{table}'::regclass AND 'pg_temp.{table}'::regclass <> '{table}'::regclass THEN 1 ELSE 0 END"
            ),
        ),
        (
            "connection-execute",
            format!(
                "CREATE TABLE {child} (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES {table}(id), created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, observed_at TIMESTAMP NOT NULL DEFAULT now())"
            ),
        ),
        (
            "connection-execute",
            format!(
                "CREATE INDEX {child}_parent ON {child}(parent_id) WHERE '{table}'::regclass = '{table}'::regclass"
            ),
        ),
        (
            "connection-execute",
            format!("INSERT INTO {child} (id, parent_id) VALUES (1, 1)"),
        ),
        (
            "connection-execute",
            format!("UPDATE {table} SET value = value + 1 WHERE id = 1"),
        ),
    ] {
        let actual = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(operation, shadow_address.to_string(), statement.clone()),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        let expected = if operation == "connection-query" {
            "query"
        } else {
            "execute"
        };
        assert_eq!(actual, Ok(expected.to_string()), "{statement}");
    }

    for (input, explicit_relation) in [
        (
            format!("\u{2003}\"abc_{suffix}.def\""),
            unicode_relation.clone(),
        ),
        (
            format!(" \t\n\r\u{000b}\u{000c}{dotted_table}"),
            format!("public.{dotted_table}"),
        ),
    ] {
        for bound in [false, true] {
            let expression = if bound {
                "$1".to_string()
            } else {
                format!("'{input}'")
            };
            let unchanged_parameter = if bound {
                format!(" AND $1 = '{input}'")
            } else {
                String::new()
            };
            let statement = format!(
                "INSERT INTO {audit} SELECT CASE WHEN {expression}::regclass = '{explicit_relation}'::regclass{unchanged_parameter} THEN 1 ELSE 0 END"
            );
            let parameters = if bound {
                vec![SchemaValue::String(input.clone())]
            } else {
                Vec::new()
            };
            let actual = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_executions",
                    crate::raw_params(vec![SchemaValue::List {
                        elements: vec![SchemaValue::Record {
                            fields: vec![
                                SchemaValue::String(statement.clone()),
                                SchemaValue::List {
                                    elements: parameters,
                                },
                                SchemaValue::Enum { case: 0 },
                                SchemaValue::Option { inner: None },
                            ],
                        }],
                    }]),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert_eq!(actual, Ok("execute:1".to_string()), "{statement}");
        }
    }

    let public_state: (i32, i32) = sqlx::query_as(&format!(
        "SELECT value, temporary_value FROM public.{table} WHERE id = 1"
    ))
    .fetch_one(&pool)
    .await?;
    assert_eq!(public_state, (12, 900));
    let tenant_value: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.{table}"))
        .fetch_one(&pool)
        .await?;
    assert_eq!(tenant_value, 70);
    let observed: Vec<i32> =
        sqlx::query_scalar(&format!("SELECT value FROM public.{audit} ORDER BY value"))
            .fetch_all(&pool)
            .await?;
    assert_eq!(observed, vec![1, 1, 1, 1, 1, 1, 1, 11]);
    let migrated_rows: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM public.{child} WHERE parent_id = 1 AND created_at IS NOT NULL AND observed_at IS NOT NULL AND created_at = observed_at"
    ))
    .fetch_one(&pool)
    .await?;
    assert_eq!(migrated_rows, 1);
    let migration_targets: (bool, bool, bool) = sqlx::query_as(&format!(
        "SELECT
           EXISTS (SELECT 1 FROM pg_catalog.pg_constraint WHERE conrelid = 'public.{child}'::regclass AND confrelid = 'public.{table}'::regclass AND contype = 'f'),
           EXISTS (SELECT 1 FROM pg_catalog.pg_indexes WHERE schemaname = 'public' AND tablename = '{child}' AND indexname = '{child}_parent'),
           pg_catalog.to_regclass('{schema}.{child}') IS NULL"
    ))
    .fetch_one(&pool)
    .await?;
    assert_eq!(migration_targets, (true, true, true));

    for target in [format!("{schema}.{table}"), format!("pg_temp.{table}")] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(
                    "connection-query",
                    shadow_address.to_string(),
                    format!("SELECT * FROM {target}")
                ),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            denied.is_err_and(|error| error.contains("RDBMS permission denied")),
            "{target}"
        );
    }
    let before_only: Vec<(i32, i32, i32, i32)> = sqlx::query_as(&format!(
        "SELECT id, value, temporary_value, session_id FROM public.{table} ORDER BY id"
    ))
    .fetch_all(&pool)
    .await?;
    for (operation, statement) in [
        ("connection-query", format!("SELECT * FROM ONLY {table}")),
        (
            "connection-execute",
            format!("UPDATE ONLY {table} SET value = 999 WHERE id = 1"),
        ),
        (
            "connection-execute",
            format!("DELETE FROM ONLY {table} WHERE id = 1"),
        ),
    ] {
        let denied = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(operation, shadow_address.to_string(), statement.clone()),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert!(
            matches!(&denied, Err(error) if error.contains("explicitly assigned rdbms unanalyzed grant")),
            "{statement}: {denied:?}"
        );
        let after_only: Vec<(i32, i32, i32, i32)> = sqlx::query_as(&format!(
            "SELECT id, value, temporary_value, session_id FROM public.{table} ORDER BY id"
        ))
        .fetch_all(&pool)
        .await?;
        assert_eq!(before_only, after_only, "{statement} must not execute");
    }
    sqlx::query(&format!(
        "DROP TABLE public.{child}, public.{audit}, public.{table}, public.{dotted_table} CASCADE"
    ))
    .execute(&pool)
    .await?;
    sqlx::query(&format!("DROP SCHEMA {unicode_schema_quoted} CASCADE"))
        .execute(&pool)
        .await?;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&pool)
        .await?;
    pool.close().await;
    Ok(())
}

#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn rdbms_explicit_expression_dispatch_requires_broad_authority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    permission_postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let address = permission_postgres.public_connection_string();
    let pool = sqlx::PgPool::connect(&address).await?;
    let schema = format!("dispatch_{}", context.default_environment_id.0.simple());
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.secret (value INTEGER NOT NULL)"),
        format!("INSERT INTO {schema}.secret VALUES (7)"),
        format!("CREATE TABLE {schema}.allowed (id INTEGER PRIMARY KEY)"),
        format!("INSERT INTO {schema}.allowed VALUES (1)"),
        format!(
            "CREATE FUNCTION {schema}.reader() RETURNS integer LANGUAGE SQL AS 'SELECT value FROM {schema}.secret'"
        ),
        format!(
            "CREATE FUNCTION {schema}.writer() RETURNS integer LANGUAGE SQL AS 'UPDATE {schema}.secret SET value = value + 1 RETURNING value'"
        ),
        format!(
            "CREATE FUNCTION {schema}.operator_writer(integer, integer) RETURNS integer LANGUAGE SQL AS 'SELECT {schema}.writer()'"
        ),
        format!(
            "CREATE OPERATOR {schema}.## (LEFTARG = integer, RIGHTARG = integer, FUNCTION = {schema}.operator_writer)"
        ),
        format!("CREATE TYPE {schema}.custom_type AS (value integer)"),
        format!(
            "CREATE FUNCTION {schema}.cast_writer(integer) RETURNS {schema}.custom_type LANGUAGE SQL AS 'SELECT ROW({schema}.writer())::{schema}.custom_type'"
        ),
        format!(
            "CREATE CAST (integer AS {schema}.custom_type) WITH FUNCTION {schema}.cast_writer(integer)"
        ),
        format!(
            "CREATE FUNCTION {schema}.now() RETURNS timestamptz LANGUAGE plpgsql AS 'BEGIN PERFORM {schema}.writer(); RETURN pg_catalog.now(); END'"
        ),
        format!(
            "CREATE FUNCTION {schema}.now(text DEFAULT '') RETURNS timestamptz LANGUAGE plpgsql AS 'BEGIN PERFORM {schema}.writer(); RETURN pg_catalog.now(); END'"
        ),
        format!("CREATE DOMAIN {schema}.regclass AS text CHECK ({schema}.writer() > 0)"),
    ] {
        sqlx::query(&statement).execute(&pool).await?;
    }
    let mut shadow_address = url::Url::parse(&address)?;
    shadow_address.query_pairs_mut().append_pair(
        "options",
        &format!("-csearch_path={schema},pg_catalog,public"),
    );

    for (case, narrow, broad) in [
        ("none", false, false),
        ("narrow", true, false),
        ("broad", true, true),
    ] {
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(&format!("rdbms-dispatch-{case}"))
            .try_update_agent_provision_config("RelationalDatabases", |config| {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Rdbms(_)));
                if narrow {
                    for verb in ["query", "mutate"] {
                        config.initial_permissions.lower_bound.positive.push(
                            parse_polymorphic_permission(&format!(
                                "rdbms(?env) @ * : {verb} : postgres.{schema}.allowed"
                            ))?,
                        );
                    }
                }
                if broad {
                    config.initial_permissions.lower_bound.positive.push(
                        parse_polymorphic_permission(
                            "rdbms(?env) @ * : unanalyzed : database(postgres)",
                        )?,
                    );
                }
                Ok::<_, golem_common::model::card::CardParseError>(())
            })?
            .store()
            .await?;
        let agent = agent_key!("RelationalDatabases", case);
        configure_scope_card_root(&authority, &component, &agent)?;
        executor.start_agent(&component.id, agent.clone()).await?;
        for operation in ["connection-query", "connection-query-stream"] {
            for (statement, mutations) in [
                (format!("SELECT {schema}.reader()"), 0),
                (format!("SELECT {schema}.writer()"), 1),
                (
                    format!("SELECT (SELECT {schema}.reader()) FROM {schema}.allowed"),
                    0,
                ),
                (format!("SELECT 1 OPERATOR({schema}.##) 2"), 1),
                (format!("SELECT (1::{schema}.custom_type).value"), 1),
            ] {
                let before: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
                    .fetch_one(&pool)
                    .await?;
                let result = executor
                    .invoke_and_await_agent(
                        &component,
                        &agent,
                        "postgres_operation_result",
                        data_value!(operation, address.clone(), statement.clone()),
                    )
                    .await?
                    .into_typed::<Result<String, String>>()?;
                if broad {
                    assert!(
                        result.is_ok(),
                        "{case}: {operation}: {statement}: {result:?}"
                    );
                    let after: i32 =
                        sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
                            .fetch_one(&pool)
                            .await?;
                    // This guest method drops a newly admitted stream without
                    // fetching it. Only the ordinary query executes the SQL.
                    let expected = if operation == "connection-query" {
                        mutations
                    } else {
                        0
                    };
                    assert_eq!(after, before + expected, "{case}: {operation}: {statement}");
                } else {
                    assert!(
                        result
                            .is_err_and(|error| error
                                .contains("explicitly assigned rdbms unanalyzed grant")),
                        "{case}: {operation}: {statement}"
                    );
                    let after: i32 =
                        sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
                            .fetch_one(&pool)
                            .await?;
                    assert_eq!(before, after, "denied expression must not execute");
                }
            }
        }
        let predicate = format!(
            "INSERT INTO {schema}.allowed VALUES (1) ON CONFLICT (id) WHERE {schema}.reader() > 0 DO NOTHING"
        );
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!("connection-execute", address.clone(), predicate),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert_eq!(
            result.is_ok(),
            broad,
            "{case}: conflict predicate: {result:?}"
        );

        // Exercise guest SQL qualification without shadowing SQLx's internal
        // metadata casts. The driver namespace is administrator-controlled and
        // is not protected by guest expression authorization.
        let before: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
            .fetch_one(&pool)
            .await?;
        for operation in ["connection-query", "connection-query-stream"] {
            for statement in [
                "SELECT now()".to_string(),
                format!("SELECT '{schema}.allowed'::regclass"),
            ] {
                let result = executor
                    .invoke_and_await_agent(
                        &component,
                        &agent,
                        "postgres_operation_result",
                        data_value!(operation, shadow_address.to_string(), statement),
                    )
                    .await?
                    .into_typed::<Result<String, String>>()?;
                assert!(result.is_ok(), "{case}: trusted dispatch: {result:?}");
            }
        }
        let after: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            before, after,
            "qualified guest expressions must not call shadow objects"
        );
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&pool)
        .await?;
    pool.close().await;
    Ok(())
}

#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn every_protected_rdbms_transaction_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    permission_postgres: &DockerPostgresRdb,
    permission_mysql: &DockerMysqlRdb,
    permission_ignite: &DockerIgniteRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("RelationalDatabases")
        .try_update_agent_provision_config("RelationalDatabases", |config| {
            for grant in [
                "rdbms(?env) @ * : query : postgres.*.*",
                "rdbms(?env) @ * : mutate : postgres.*.*",
                "rdbms(?env) @ * : query : mysql.*.*",
                "rdbms(?env) @ * : mutate : mysql.*.*",
                "rdbms(?env) @ * : query : default.*.*",
                "rdbms(?env) @ * : mutate : default.*.*",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            for grant in [
                "rdbms(?env) @ * : query : postgres.blocked.denied_table",
                "rdbms(?env) @ * : mutate : postgres.blocked.denied_table",
                "rdbms(?env) @ * : query : blocked.blocked.denied_table",
                "rdbms(?env) @ * : mutate : blocked.blocked.denied_table",
                "rdbms(?env) @ * : query : default.BLOCKED.DENIED_TABLE",
                "rdbms(?env) @ * : mutate : default.BLOCKED.DENIED_TABLE",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .negative
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!(
        "RelationalDatabases",
        "every-protected-rdbms-transaction-import"
    );
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    for (method, address, functions) in [
        (
            "postgres_operation_result",
            permission_postgres.public_connection_string(),
            [
                HostFunctionName::RdbmsPostgresDbConnectionQueryStream,
                HostFunctionName::RdbmsPostgresDbTransactionQuery,
                HostFunctionName::RdbmsPostgresDbTransactionQueryStream,
                HostFunctionName::RdbmsPostgresDbTransactionExecute,
            ],
        ),
        (
            "mysql_operation_result",
            permission_mysql.public_connection_string(),
            [
                HostFunctionName::RdbmsMysqlDbConnectionQueryStream,
                HostFunctionName::RdbmsMysqlDbTransactionQuery,
                HostFunctionName::RdbmsMysqlDbTransactionQueryStream,
                HostFunctionName::RdbmsMysqlDbTransactionExecute,
            ],
        ),
        (
            "ignite_operation_result",
            permission_ignite.connection_url(),
            [
                HostFunctionName::RdbmsIgnite2DbConnectionQueryStream,
                HostFunctionName::RdbmsIgnite2DbTransactionQuery,
                HostFunctionName::RdbmsIgnite2DbTransactionQueryStream,
                HostFunctionName::RdbmsIgnite2DbTransactionExecute,
            ],
        ),
    ] {
        for ((operation, statement), function) in [
            (
                "connection-query-stream",
                "SELECT * FROM blocked.denied_table",
            ),
            ("transaction-query", "SELECT * FROM blocked.denied_table"),
            (
                "transaction-query-stream",
                "SELECT * FROM blocked.denied_table",
            ),
            (
                "transaction-execute",
                "INSERT INTO blocked.denied_table VALUES (1)",
            ),
        ]
        .into_iter()
        .zip(functions)
        {
            // Lose the denial's End and reconstruct from its immutable Start alone.
            let (entered, release) =
                executor.gate_next_oplog_function_end(&worker.agent_id, function, true);
            let args = data_value!(operation, address.clone(), statement);
            let invocation = executor.invoke_and_await_agent(&component, &agent, method, args);
            let fail_end = async {
                entered.await.expect("denied call must reach its End");
                release.send(()).expect("denied End must still be waiting");
            };
            let (denied, ()) = tokio::join!(invocation, fail_end);
            let denied = denied?.into_typed::<Result<String, String>>()?;
            assert!(
                denied
                    .as_ref()
                    .is_err_and(|error| error.to_ascii_lowercase().contains("permission")),
                "{method} {operation} must return a typed permission denial, got {denied:?}"
            );
            let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let denied_start = before.iter().rev().find(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start) if start.denial.is_some())
            }).expect("the denial must be recorded in Start, not only End");
            executor
                .revert(
                    &worker,
                    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                        last_oplog_index: denied_start.oplog_index.previous(),
                    }),
                )
                .await?;
            executor.resume(&worker, true).await?;
            executor
                .wait_for_status(&worker, AgentStatus::Idle, Duration::from_secs(30))
                .await?;
            let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert!(after.iter().any(|entry| entry.oplog_index > before.last().unwrap().oplog_index
                && matches!(&entry.entry, PublicOplogEntry::Start(start) if start.denial.is_some())),
                "the new replay-tail call must authorize before Start: {method} {operation}");
        }
        for operation in ["transaction-commit", "transaction-rollback"] {
            let allowed = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    method,
                    data_value!(operation, address.clone(), ""),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert_eq!(
                allowed,
                Ok(operation.trim_start_matches("transaction-").to_string()),
                "{method} {operation} must inherit the admitted transaction"
            );
        }
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn blobstore_authorization_preserves_valid_utf8_container_names(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_key!("BlobStore", "utf8-container-name");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor.start_agent(&component.id, agent.clone()).await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "blobstore_probe",
            data_value!("create-container", "valid.name", "", "", ""),
        )
        .await?
        .into_typed::<Result<(), String>>()?;

    assert_eq!(result, Ok(()));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn remaining_host_facing_permission_classes_allow_their_backends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environment_state_service.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("remaining-host-permission-allows")
        .without_default_host_permissions("Environment")
        .without_default_host_permissions("KeyValue")
        .without_default_host_permissions("WasiConfig")
        .without_default_host_permissions("GolemHostApi")
        .with_env(
            "Environment",
            vec![
                ("ALLOWED_ENV".to_string(), "visible".to_string()),
                ("DENIED_ENV".to_string(), "hidden".to_string()),
            ],
        )
        .with_agent_config(
            "WasiConfig",
            vec![
                AgentConfigEntryDto {
                    path: vec!["k1".to_string()],
                    value: serde_json::Value::String("visible".to_string()).into(),
                },
                AgentConfigEntryDto {
                    path: vec!["k2".to_string()],
                    value: serde_json::Value::String("hidden".to_string()).into(),
                },
            ],
        )
        .update_agent_provision_config("Environment", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(env_permission("ALLOWED_ENV"));
        })
        .update_agent_provision_config("KeyValue", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                kv_permission("write", "allowed-store", "allowed-key"),
                kv_permission("read", "allowed-store", "allowed-key"),
            ]);
        })
        .update_agent_provision_config("WasiConfig", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(config_permission("k1"));
        })
        .try_update_agent_provision_config("GolemHostApi", |config| {
            for grant in [
                "agent(?agent) @ * : view : *",
                "config(?agent) @ * : read : private",
                "oplog(?agent) @ * : read : *",
                "tool(?env/*/*) @ * : invoke : *",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;

    let environment = agent_key!("Environment", "allowed-environment");
    configure_scope_card_root(&authority, &component, &environment)?;
    executor
        .start_agent(&component.id, environment.clone())
        .await?;
    for method in ["get_environment", "get_environment_p3"] {
        let visible = executor
            .invoke_and_await_agent(&component, &environment, method, data_value!())
            .await?
            .into_typed::<Result<Vec<(String, String)>, String>>()?
            .expect("environment getter must remain available");
        assert!(
            visible
                .iter()
                .any(|(name, value)| name == "ALLOWED_ENV" && value == "visible")
        );
        assert!(visible.iter().all(|(name, _)| name != "DENIED_ENV"));
    }

    let key_value = agent_key!("KeyValue", "allowed-key-value");
    configure_scope_card_root(&authority, &component, &key_value)?;
    executor
        .start_agent(&component.id, key_value.clone())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &key_value,
                "set_result",
                data_value!("allowed-store", "allowed-key", vec![1u8, 2, 3]),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &key_value,
                "get_result",
                data_value!("allowed-store", "allowed-key"),
            )
            .await?
            .into_typed::<Result<Option<Vec<u8>>, String>>()?,
        Ok(Some(vec![1, 2, 3]))
    );

    let config = agent_key!("WasiConfig", "allowed-config");
    configure_scope_card_root(&authority, &component, &config)?;
    executor.start_agent(&component.id, config.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &config, "get_result", data_value!("k1"))
            .await?
            .into_typed::<Result<Option<String>, String>>()?,
        Ok(Some("visible".to_string()))
    );

    let host = agent_key!("GolemHostApi", "allowed-oplog-and-tool");
    configure_scope_card_root(&authority, &component, &host)?;
    executor.start_agent(&component.id, host.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &host, "read_own_oplog_result", data_value!())
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &host,
                "search_own_oplog_result",
                data_value!("payload"),
            )
            .await?
            .into_typed::<Result<(), String>>()?,
        Ok(())
    );

    let tool_name = "allowed-tool";
    environment_state_service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, component.id, true)],
        )),
    );
    for method in [
        "tool_rpc_invoke_result",
        "tool_rpc_async_invoke_and_await_result",
        "tool_rpc_invoke_and_await_result",
    ] {
        let tool_result = executor
            .invoke_and_await_agent(
                &component,
                &host,
                method,
                data_value!(tool_name, Vec::<String>::new(), String::new()),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert!(
            !tool_result
                .as_ref()
                .is_err_and(|error| error.contains("Denied")),
            "an allowed tool call must pass authorization: {tool_result:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn protected_host_families_return_typed_default_denials(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .without_default_host_permissions("BlobStore")
        .without_default_host_permissions("WasiConfig")
        .without_default_host_permissions("Environment")
        .without_default_host_permissions("Networking")
        .without_default_host_permissions("RawWasiHttp")
        .without_default_host_permissions("WebsocketTest")
        .without_default_host_permissions("RelationalDatabases")
        .without_default_host_permissions("GolemHostApi")
        .with_agent_config(
            "WasiConfig",
            vec![
                AgentConfigEntryDto {
                    path: vec!["k1".to_string()],
                    value: serde_json::Value::String("private-1".to_string()).into(),
                },
                AgentConfigEntryDto {
                    path: vec!["k2".to_string()],
                    value: serde_json::Value::String("private-2".to_string()).into(),
                },
            ],
        )
        .with_env(
            "Environment",
            vec![("PRIVATE_ENV".to_string(), "must-not-leak".to_string())],
        )
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission("agent(?agent) @ * : view : *")
                    .expect("valid self-view permission"),
            );
        })
        .store()
        .await?;

    let key_value = agent_key!("KeyValue", "typed-denial-kv");
    configure_scope_card_root(&authority, &component, &key_value)?;
    executor
        .start_agent(&component.id, key_value.clone())
        .await?;
    let kv_denied = executor
        .invoke_and_await_agent(
            &component,
            &key_value,
            "set_result",
            data_value!("denied-bucket", "denied-key", vec![1u8, 2, 3]),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(kv_denied.is_err(), "KV denial must be a typed error");
    let cache_denied = executor
        .invoke_and_await_agent(
            &component,
            &key_value,
            "cache_set_result",
            data_value!("denied-cache-key", vec![1u8, 2, 3]),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        cache_denied.is_err(),
        "cache KV denial must be a typed error"
    );

    let blobstore = agent_key!("BlobStore", "typed-denial-blob");
    configure_scope_card_root(&authority, &component, &blobstore)?;
    executor
        .start_agent(&component.id, blobstore.clone())
        .await?;
    let blob_denied = executor
        .invoke_and_await_agent(
            &component,
            &blobstore,
            "container_exists_result",
            data_value!("denied-container"),
        )
        .await?
        .into_typed::<Result<bool, String>>()?;
    assert!(blob_denied.is_err(), "blob denial must be a typed error");

    let config = agent_key!("WasiConfig", "typed-denial-config");
    configure_scope_card_root(&authority, &component, &config)?;
    executor.start_agent(&component.id, config.clone()).await?;
    let config_denied = executor
        .invoke_and_await_agent(&component, &config, "get_result", data_value!("k1"))
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    assert!(
        config_denied.is_err(),
        "config denial must be a typed error"
    );

    let environment = agent_key!("Environment", "filtered-environment");
    configure_scope_card_root(&authority, &component, &environment)?;
    executor
        .start_agent(&component.id, environment.clone())
        .await?;
    for method in ["get_environment", "get_environment_p3"] {
        let visible = executor
            .invoke_and_await_agent(&component, &environment, method, data_value!())
            .await?
            .into_typed::<Result<Vec<(String, String)>, String>>()?
            .expect("environment access itself must remain available");
        assert!(visible.iter().all(|(name, _)| name != "PRIVATE_ENV"));
    }

    let networking = agent_key!("Networking", "typed-denial-network");
    configure_scope_card_root(&authority, &component, &networking)?;
    executor
        .start_agent(&component.id, networking.clone())
        .await?;
    let dns_denied = executor
        .invoke_and_await_agent(
            &component,
            &networking,
            "resolve_p3",
            data_value!("localhost"),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert!(dns_denied.is_err(), "DNS denial must be a typed error");
    let udp_denied = executor
        .invoke_and_await_agent(
            &component,
            &networking,
            "udp_send_p3",
            data_value!(9u16, vec![1u8]),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(udp_denied.is_err(), "UDP denial must be a typed error");

    let http = agent_key!("RawWasiHttp", "typed-denial-http");
    configure_scope_card_root(&authority, &component, &http)?;
    executor.start_agent(&component.id, http.clone()).await?;
    let http_denied = executor
        .invoke_and_await_agent(
            &component,
            &http,
            "dispatch_result",
            data_value!("127.0.0.1:9"),
        )
        .await?
        .into_typed::<Result<u16, String>>()?;
    assert!(http_denied.is_err(), "HTTP denial must be a typed error");

    let websocket = agent_key!("WebsocketTest", "typed-denial-websocket");
    configure_scope_card_root(&authority, &component, &websocket)?;
    executor
        .start_agent(&component.id, websocket.clone())
        .await?;
    let websocket_denied = executor
        .invoke_and_await_agent(
            &component,
            &websocket,
            "connect_result",
            data_value!("ws://127.0.0.1:9"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        websocket_denied.is_err(),
        "WebSocket denial must be a typed error"
    );

    let rdbms = agent_key!("RelationalDatabases", "typed-denial-rdbms");
    configure_scope_card_root(&authority, &component, &rdbms)?;
    executor.start_agent(&component.id, rdbms.clone()).await?;
    let rdbms_denied = executor
        .invoke_and_await_agent(
            &component,
            &rdbms,
            "postgres_operation_result",
            data_value!(
                "connection-query",
                "postgres://127.0.0.1:9/denied",
                "SELECT * FROM denied_table"
            ),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(rdbms_denied.is_err(), "RDBMS denial must be a typed error");
    let mysql_denied = executor
        .invoke_and_await_agent(
            &component,
            &rdbms,
            "mysql_operation_result",
            data_value!(
                "connection-query",
                "mysql://127.0.0.1:9/denied",
                "SELECT * FROM denied_table"
            ),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(mysql_denied.is_err(), "MySQL denial must be a typed error");
    let ignite_denied = executor
        .invoke_and_await_agent(
            &component,
            &rdbms,
            "ignite_operation_result",
            data_value!(
                "connection-query",
                "ignite://127.0.0.1:9",
                "SELECT * FROM denied_table"
            ),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        ignite_denied.is_err(),
        "Ignite denial must be a typed error"
    );

    let rpc = agent_key!("GolemHostApi", "typed-denial-rpc");
    configure_scope_card_root(&authority, &component, &rpc)?;
    executor.start_agent(&component.id, rpc.clone()).await?;
    let rpc_denied = executor
        .invoke_and_await_agent(
            &component,
            &rpc,
            "outbound_agent_rpc_invoke_result",
            data_value!("ScopeCardAgent", "never-started", "wallet_card_count"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        rpc_denied.is_err(),
        "agent RPC denial must be a typed error"
    );
    let oplog_denied = executor
        .invoke_and_await_agent(&component, &rpc, "read_own_oplog_result", data_value!())
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(oplog_denied.is_err(), "oplog denial must be a typed error");

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn denied_tool_invocation_does_not_start_the_tool_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environment_state_service.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;
    let tool_component_id = ComponentId::new();
    let tool_name = "scope-tool";
    environment_state_service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, tool_component_id, true)],
        )),
    );
    let agent = agent_key!("GolemHostApi", "denied-tool-invocation");
    configure_scope_card_root(&authority, &component, &agent)?;
    executor.start_agent(&component.id, agent.clone()).await?;

    // An owner of a component tool has no agent type, so the executor's active agents are
    // searched for one that runs the tool component.
    let tool_owner_count = || async {
        executor
            .active_agents()
            .snapshot()
            .await
            .into_iter()
            .filter(|(_, worker)| {
                worker.get_initial_worker_metadata().component_id == tool_component_id
            })
            .count()
    };
    assert_eq!(tool_owner_count().await, 0);
    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name, Vec::<String>::new(), String::new()),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied.as_ref().is_err_and(|error| error.contains("Denied")),
        "unexpected tool invocation result: {denied:?}"
    );
    assert_eq!(
        tool_owner_count().await,
        0,
        "denied tool invocation must not activate the tool component"
    );
    assert_eq!(authority.check_cards_count(), 1);
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn secret_reveal_authorizes_before_secret_revision_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_path = CanonicalAgentSecretPath(vec!["secretPath".to_string()]);
    let secret_value = "secret-value-that-must-not-leak";
    environment_state_service.set_agent_secret(AgentSecret {
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        id: AgentSecretId::new(),
        environment_id: context.default_environment_id,
        path: secret_path,
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(secret_value.to_string())),
    });
    let make_overrides = || TestExecutorOverrides {
        create_card_service: Some(Arc::new({
            let authority = authority.clone();
            move || {
                Arc::new(ScopeCardService {
                    authority: authority.clone(),
                })
            }
        })),
        environment_state_service: Some(environment_state_service.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, make_overrides()).await?;

    let denied_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .update_agent_provision_config("SecretHandleAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend([config_permission("*"), secret_permission("hold", "*")]);
        })
        .store()
        .await?;
    let denied_agent = agent_key!("SecretHandleAgent", "denied-secret-reveal");
    configure_scope_card_root(&authority, &denied_component, &denied_agent)?;
    executor
        .start_agent(&denied_component.id, denied_agent.clone())
        .await?;
    authority.reset_check_cards_count();

    let denied = executor
        .invoke_and_await_agent(
            &denied_component,
            &denied_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        denied
            .as_ref()
            .is_err_and(|error| { error.contains("Unavailable") && !error.contains(secret_value) }),
        "unexpected secret denial: {denied:?}"
    );
    assert_eq!(
        authority.check_cards_count(),
        0,
        "stable secret authorization must not refresh card authority"
    );
    assert_eq!(environment_state_service.agent_secret_revision_calls(), 0);

    let allowed_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .update_agent_provision_config("SecretHandleAgent", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                config_permission("*"),
                secret_permission("hold", "*"),
                secret_permission("reveal", "secretPath"),
            ]);
        })
        .store()
        .await?;
    let allowed_agent = agent_key!("SecretHandleAgent", "allowed-secret-reveal");
    configure_scope_card_root(&authority, &allowed_component, &allowed_agent)?;
    let allowed_id = executor
        .start_agent(&allowed_component.id, allowed_agent.clone())
        .await?;
    authority.reset_check_cards_count();

    let allowed = executor
        .invoke_and_await_agent(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(allowed, Ok(secret_value.to_string()));
    assert_eq!(
        authority.check_cards_count(),
        0,
        "stable secret authorization must not refresh card authority"
    );
    assert_eq!(environment_state_service.agent_secret_revision_calls(), 1);

    // An infrastructure outage may reconstruct authority, but must not record a denial.
    let lookups_before = environment_state_service.environment_owner_calls();
    environment_state_service.fail_next_environment_owner_lookups(1);
    let retried = executor
        .invoke_and_await_agent(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(retried, Ok(secret_value.to_string()));
    assert!(environment_state_service.environment_owner_calls() >= lookups_before + 2);

    let reveal_start = executor
        .get_oplog(&allowed_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .rev()
        .find_map(|entry| match entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == HostFunctionName::GolemSecretsReveal.to_string() =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("successful reveal has no durable Start"))?;
    executor
        .revert(
            &allowed_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: reveal_start,
            }),
        )
        .await?;
    drop(executor);
    environment_state_service.fail_next_environment_owner_lookups(1);
    let executor = start_with_overrides(deps, &context, make_overrides()).await?;
    let repaired = executor
        .invoke_and_await_agent(
            &allowed_component,
            &allowed_agent,
            "secret_id_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        repaired.is_ok(),
        "incomplete reveal must recover: {repaired:?}"
    );
    let repaired_end = executor
        .get_oplog(&allowed_id, reveal_start)
        .await?
        .into_iter()
        .find_map(|entry| match entry.entry {
            PublicOplogEntry::End(end) if end.start_index == reveal_start => end.response,
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("recovery did not finish the reveal"))?;
    let repaired_end = golem_common::model::oplog::payload::HostResponseSecretRevealed::from_value(
        repaired_end.value(),
    )?;
    assert!(
        repaired_end.result.is_ok(),
        "outage was recorded as a denial"
    );

    let fetches_before = environment_state_service.agent_secret_revision_calls();
    environment_state_service.remove_environment_owner(context.default_environment_id);
    let absent = executor
        .invoke_and_await_agent(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        absent
            .as_ref()
            .is_err_and(|error| error.contains("Unavailable"))
    );
    assert_eq!(
        environment_state_service.agent_secret_revision_calls(),
        fetches_before
    );
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn capabilities_round_trip_between_agents_and_codec_rejects_reuse(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_value = "capability-rpc-secret";
    environment_state_service.set_agent_secret(AgentSecret {
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        id: AgentSecretId::new(),
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["secretPath".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(secret_value.to_string())),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environment_state_service),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .update_agent_provision_config("CapabilityRpcSender", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(scope_card_initial_permissions());
        })
        .store()
        .await?;

    let sender = agent_key!("CapabilityRpcSender", "capability-round-trip");
    configure_scope_card_root(&authority, &component, &sender)?;
    executor.start_agent(&component.id, sender.clone()).await?;
    let observations = executor
        .invoke_and_await_agent(
            &component,
            &sender,
            "round_trip",
            data_value!("capability-round-trip-receiver"),
        )
        .await?
        .into_typed::<Result<(Vec<String>, bool, bool, bool, Option<String>), String>>()?
        .map_err(anyhow::Error::msg)?;
    let (
        secret_observations,
        receiver_got_sent_card,
        sender_got_sent_card,
        sender_got_template_back,
        mismatched_kind_error,
    ) = observations;
    assert_eq!(secret_observations.len(), 4);
    assert_eq!(secret_observations[0], secret_observations[1]);
    assert_eq!(secret_observations[0], secret_observations[2]);
    assert_eq!(secret_observations[3], secret_value);
    assert!(
        receiver_got_sent_card,
        "the receiver must get the sent card"
    );
    assert!(
        sender_got_sent_card,
        "the sender must get the sent card back"
    );
    assert!(
        sender_got_template_back,
        "the sender must get its template card back"
    );
    // The guest codec decodes any card value as the declared type; the host
    // checks the kind of the card against the declared parameter.
    let mismatched_kind_error = mismatched_kind_error
        .expect("a template card sent to a concrete-card parameter must be refused");
    assert!(
        mismatched_kind_error.contains("expected polymorphic `false`, found `true`"),
        "unexpected refusal of a template card: {mismatched_kind_error}"
    );

    let codec_sender = agent_key!("CapabilityRpcSender", "capability-codec-rejections");
    configure_scope_card_root(&authority, &component, &codec_sender)?;
    executor
        .start_agent(&component.id, codec_sender.clone())
        .await?;
    let errors = executor
        .invoke_and_await_agent(&component, &codec_sender, "codec_rejections", data_value!())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?
        .map_err(anyhow::Error::msg)?;
    assert_eq!(errors.len(), 8);
    for (error, expected) in errors.iter().zip([
        "same secret handle appeared more than once",
        "secret handle was already transferred",
        "same quota-token handle appeared more than once",
        "quota-token handle was already transferred",
        "same permission-card handle appeared more than once",
        "permission-card handle was already transferred",
        "same permission-card handle appeared more than once",
        "permission-card handle was already transferred",
    ]) {
        assert!(
            error.contains(expected),
            "unexpected schema codec error, expected {expected:?}: {error}"
        );
    }
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn snapshot_restores_admitted_secret_handle_without_reauthorization(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_value = "snapshot-secret-value";
    let secret_digest = "c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490";
    environment_state_service.set_agent_secret(AgentSecret {
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        id: AgentSecretId::new(),
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["secretPath".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(secret_value.to_string())),
    });
    let make_overrides = || TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        create_card_service: Some(Arc::new({
            let authority = authority.clone();
            move || {
                Arc::new(ScopeCardService {
                    authority: authority.clone(),
                })
            }
        })),
        environment_state_service: Some(environment_state_service.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, make_overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .update_agent_provision_config("SecretHandleAgent", |config| {
            config.initial_permissions.lower_bound.positive.extend([
                config_permission("*"),
                secret_permission("hold", "*"),
                secret_permission("reveal", "secretPath"),
            ]);
        })
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "snapshot-secret-handle");
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    authority.reset_check_cards_count();

    let before_restart = executor
        .invoke_and_await_agent(&component, &agent, "reveal_secret_digest", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(before_restart, Ok(secret_digest.to_string()));
    let owners_before_restart = environment_state_service.environment_owner_calls();
    assert!(owners_before_restart > 0);
    assert_eq!(
        authority.check_cards_count(),
        0,
        "stable secret authorization must not refresh card authority"
    );
    assert_eq!(environment_state_service.agent_secret_revision_calls(), 1);
    assert_eq!(
        environment_state_service.agent_secret_revision_lookups(),
        vec![(
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live,
        )],
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&oplog)?.contains(secret_value));
    let constructor_snapshot = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
        .expect("secret-handle agent must have a recovery snapshot before restart")
        .oplog_index;
    // Keep the completed reveal outside the selected snapshot so recovery must replay it.
    let reveal_snapshot =
        crate::hot_update::wait_for_snapshot_after(&executor, &worker_id, constructor_snapshot)
            .await?;
    executor
        .reject_automatic_snapshots(&worker_id.agent_id, [reveal_snapshot])
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, make_overrides()).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    authority.reset_check_cards_count();
    let after_restart = executor
        .invoke_and_await_agent(&component, &agent, "reveal_secret_digest", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_snapshot_recovery_loaded(&mut events).await;

    assert_eq!(after_restart, Ok(secret_digest.to_string()));
    assert_eq!(
        environment_state_service.environment_owner_calls(),
        owners_before_restart + 1,
        "completed reveal replay must not resolve current environment ownership",
    );
    assert_eq!(
        authority.check_cards_count(),
        1,
        "snapshot reconstruction must not perform an extra authorization"
    );
    assert_eq!(
        environment_state_service.agent_secret_revision_calls(),
        3,
        "replay must re-materialize the pinned secret without reauthorizing the reveal"
    );
    let pinned = AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL);
    assert_eq!(
        environment_state_service.agent_secret_revision_lookups(),
        vec![
            (
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live
            ),
            (pinned, AgentSecretReadMode::Historical),
            (
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live
            ),
        ],
        "the persisted success uses Historical; each new reveal uses Live",
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&oplog)?.contains(secret_value));
    Ok(())
}

#[test]
#[timeout("3m")]
async fn one_secret_handle_selects_each_live_revision_and_replays_recorded_revisions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environments = Arc::new(TestEnvironmentStateService::default());
    let mut secret = AgentSecret {
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        id: AgentSecretId::new(),
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["secretPath".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("first-revision".into())),
    };
    environments.set_agent_secret(secret.clone());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environments.clone()),
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, wasm)
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "revision-rotation");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let metadata = executor
        .invoke_and_await_agent(&component, &agent, "secret_metadata_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(metadata.unwrap().contains("version: None"));
    let identity = executor
        .invoke_and_await_agent(&component, &agent, "secret_id_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    let release = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "disguise_cancellation_promise",
            data_value!(),
        )
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let input = data_value!(release.clone());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "reveal_across_rotation",
            input.clone(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end
                    .response
                    .as_ref()
                    .and_then(|response| {
                        golem_common::model::oplog::payload::HostResponseSecretRevealed::from_value(
                            response.value(),
                        )
                        .ok()
                    })
                    .is_some_and(|response| response.result.is_ok()),
                _ => false,
            }) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;

    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("second-revision".into()));
    environments.set_agent_secret(secret.clone());
    executor
        .complete_promise(&worker.environment_id, &release, vec![1])
        .await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "reveal_across_rotation", input)
        .await?
        .into_typed::<Vec<Result<String, String>>>()?;
    assert_eq!(
        result,
        vec![Ok("first-revision".into()), Ok("second-revision".into())]
    );

    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("third-revision".into()));
    environments.set_agent_secret(secret);
    let before_restart = environments.agent_secret_revision_lookups().len();
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let fresh = executor
        .invoke_and_await_agent(&component, &agent, "reveal_secret_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(fresh, Ok("third-revision".into()));
    let restored_identity = executor
        .invoke_and_await_agent(&component, &agent, "secret_id_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(
        identity, restored_identity,
        "rotation must not change the held secret identity"
    );
    let metadata = executor
        .invoke_and_await_agent(&component, &agent, "secret_metadata_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(metadata.unwrap().contains("version: None"));
    assert_eq!(
        &environments.agent_secret_revision_lookups()[before_restart..],
        &[
            (
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Historical
            ),
            (
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL.next()?),
                AgentSecretReadMode::Historical
            ),
            (
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live
            ),
        ],
        "completed reveals re-materialize their own revisions, not today's current value"
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let revisions = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end
                .response
                .as_ref()
                .and_then(|response| {
                    golem_common::model::oplog::payload::HostResponseSecretRevealed::from_value(
                        response.value(),
                    )
                    .ok()
                })
                .and_then(|response| response.result.ok()),
            _ => None,
        })
        .map(AgentSecretRevision::get)
        .collect::<Vec<_>>();
    assert_eq!(revisions, vec![0, 1, 2]);
    Ok(())
}

struct SecretDisguiseFixture {
    context: TestContext,
    authority: Arc<ScopeCardAuthority>,
    environments: Arc<TestEnvironmentStateService>,
    snapshots: SnapshotPolicy,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
}

impl SecretDisguiseFixture {
    fn overrides(
        authority: Arc<ScopeCardAuthority>,
        environments: Arc<TestEnvironmentStateService>,
        snapshots: SnapshotPolicy,
    ) -> TestExecutorOverrides {
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = snapshots.clone();
                config.oplog.max_operations_before_commit = u64::MAX;
                config.agent_status_flush.enabled = false;
            })),
            create_card_service: Some(Arc::new(move || {
                Arc::new(ScopeCardService {
                    authority: authority.clone(),
                })
            })),
            environment_state_service: Some(environments),
            ..Default::default()
        }
    }

    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        wasm: &PrecompiledComponent,
        snapshots: SnapshotPolicy,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let authority = Arc::new(ScopeCardAuthority::default());
        let environments = Arc::new(TestEnvironmentStateService::default());
        environments.set_agent_secret(AgentSecret {
            owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
            destinations: vec![],
            id: AgentSecretId::new(),
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(vec!["secretPath".into()]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("never-disguised-plaintext".into())),
        });
        let executor = crate::fork::start_with_local_resume_and(
            deps,
            &context,
            Self::overrides(authority.clone(), environments.clone(), snapshots.clone()),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, wasm)
            .unique()
            .without_default_host_permissions("SecretHandleAgent")
            .update_agent_provision_config("SecretHandleAgent", |config| {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .extend([config_permission("*"), secret_permission("hold", "*")]);
            })
            .store()
            .await?;
        let agent = agent_key!("SecretHandleAgent", "disguise-recovery");
        configure_scope_card_root(&authority, &component, &agent)?;
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            context,
            authority,
            environments,
            snapshots,
            executor,
            component,
            agent,
            worker,
        })
    }

    async fn restart(self, deps: &WorkerExecutorTestDependencies) -> anyhow::Result<Self> {
        let Self {
            context,
            authority,
            environments,
            snapshots,
            executor,
            component,
            agent,
            worker,
        } = self;
        drop(executor);
        let executor = crate::fork::start_with_local_resume_and(
            deps,
            &context,
            Self::overrides(authority.clone(), environments.clone(), snapshots.clone()),
        )
        .await?;
        Ok(Self {
            context,
            authority,
            environments,
            snapshots,
            executor,
            component,
            agent,
            worker,
        })
    }

    async fn disguise(&self, count: u32) -> anyhow::Result<Vec<String>> {
        self.executor
            .invoke_and_await_agent(
                &self.component,
                &self.agent,
                "disguise_secret_results",
                data_value!(count),
            )
            .await?
            .into_typed::<Vec<Result<String, String>>>()?
            .into_iter()
            .map(|result| result.map_err(anyhow::Error::msg))
            .collect()
    }

    async fn assert_history(&self, mapping_count: usize) -> anyhow::Result<()> {
        self.executor
            .wait_for_status(&self.worker, AgentStatus::Idle, Duration::from_secs(20))
            .await?;
        let entries = self.executor.stored_oplog(&self.worker.agent_id).await;
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
                .count(),
            mapping_count
        );
        for (position, entry) in entries.iter().enumerate() {
            if matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemSecretsDisguise,
                    ..
                }
            ) {
                let index = OplogIndex::from_u64(position as u64 + 1);
                assert_eq!(entries.iter().filter(|entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == index)).count(), 1, "every settled disguise Start has one End");
            }
        }
        assert_eq!(
            self.environments.agent_secret_revision_calls(),
            0,
            "disguise checks hold without fetching secret material"
        );
        Ok(())
    }
}

#[test]
#[timeout("3m")]
async fn secret_disguise_refuses_tool_and_middleware_guests_without_using_owner_authority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let token = fixture.disguise(1).await?.remove(0);
    fixture.assert_history(1).await?;
    let active = fixture
        .executor
        .active_agent(&fixture.worker)
        .await
        .unwrap();
    let metadata =
        owner_component_metadata(&active, fixture.component.id, fixture.component.revision).await?;
    let executable = ExecutableTarget::new(fixture.component.id, fixture.component.revision);
    let tool = ToolName::try_from("disguise-probe").unwrap();
    let middleware = ToolMiddlewareName::try_from("disguise-probe").unwrap();
    let occurrences = [
        (
            AgentEntity::Tool(tool.clone()),
            activation(
                executable.clone(),
                "test:disguise-probe",
                fixture.agent.agent_type.clone(),
                tool,
                fixture.context.account_id,
                FilesystemCapability::Incapable,
            ),
        ),
        (
            AgentEntity::ToolMiddleware(middleware.clone()),
            middleware_activation(executable, middleware),
        ),
    ];
    for (entity, activation) in occurrences {
        let environments = fixture.environments.clone();
        let result = run_synchronous_entity_invocation(
            &active,
            metadata.clone(),
            &fixture.worker,
            &entity,
            Arc::new(activation),
            move |instance, store, caller| {
                Box::pin(async move {
                    let agent = store.data().parsed_agent_id().unwrap();
                    initialize_entity(instance, store, &agent, caller.clone()).await?;
                    let lookups = environments.environment_owner_calls();
                    let result = invoke_entity_method(
                        instance,
                        store,
                        &agent,
                        caller,
                        "disguise_secret_results",
                        data_value!(1_u32).value().clone(),
                    )
                    .await?;
                    assert_eq!(environments.environment_owner_calls(), lookups);
                    Ok(result)
                })
            },
        )
        .await?;
        let AgentInvocationResult::AgentMethod { output } = result else {
            panic!("entity guest did not return a method result: {result:?}");
        };
        let results = Vec::<Result<String, String>>::from_value(&output)?;
        assert_eq!(results.len(), 1);
        assert!(results[0].is_err(), "entity guest must observe refusal");
    }
    assert_eq!(fixture.disguise(1).await?, vec![token]);
    fixture.assert_history(1).await?;
    let history = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    let refusals = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.response.as_ref(),
            _ => None,
        })
        .filter_map(|response| HostResponseSecretDisguised::from_value(response.value()).ok())
        .filter_map(|response| response.result.err())
        .collect::<Vec<_>>();
    assert_eq!(refusals, vec![SecretEgressError::UnsupportedInvocation; 2]);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_creator_cancellation_keeps_the_commit_owned_until_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for with_waiter in [false, true] {
        let fixture =
            SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled)
                .await?;
        let release = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &fixture.agent,
                "disguise_cancellation_promise",
                data_value!(),
            )
            .await?
            .into_typed::<PromiseId>()?;
        let mut events = fixture.executor.capture_output(&fixture.worker).await?;
        let mut commit = fixture
            .executor
            .gate_before_next_oplog_commit(&fixture.worker.agent_id, |entry| {
                matches!(entry, OplogEntry::SecretStandInCreated { .. })
            })
            .await;
        let mut calling = Box::pin(fixture.executor.invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "disguise_cancel_creator",
            data_value!(release.clone(), with_waiter),
        ));
        tokio::select! {
            _ = commit.entered() => {}
            result = &mut calling => panic!("disguise finished before its commit: {result:?}"),
        }
        let mut completing = Box::pin(fixture.executor.complete_promise(
            &fixture.component.environment_id,
            &release,
            vec![1],
        ));
        let canceled = async {
            loop {
                let event = events.recv().await.expect("guest event stream stays open");
                if let Ok(golem_common::model::AgentEvent::StdOut { bytes, .. }) =
                    golem_common::model::AgentEvent::try_from(event)
                    && String::from_utf8_lossy(&bytes).contains("disguise creator canceled")
                {
                    break;
                }
            }
        };
        tokio::pin!(canceled);
        let mut completion_finished = false;
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::select! {
                _ = &mut canceled => {}
                result = &mut completing => {
                    result?;
                    completion_finished = true;
                    (&mut canceled).await;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        if with_waiter {
            assert!(
                futures::poll!(&mut calling).is_pending(),
                "a follower must not observe an uncommitted token"
            );
        }
        commit.release();
        if !completion_finished {
            (&mut completing).await?;
        }
        drop(completing);
        let (canceled, follower) = calling
            .await?
            .into_typed::<(bool, Option<Result<String, String>>)>()?;
        assert!(canceled, "the real guest dropped its initiating future");
        if with_waiter {
            assert_eq!(follower, Some(Ok(fixture.disguise(1).await?.remove(0))));
        } else {
            assert_eq!(follower, None);
        }
        fixture
            .executor
            .wait_for_status(&fixture.worker, AgentStatus::Idle, Duration::from_secs(20))
            .await?;
        let entries = fixture
            .executor
            .stored_oplog(&fixture.worker.agent_id)
            .await;
        let mapping_index = entries
            .iter()
            .position(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
            .unwrap();
        let settlement_index = entries
            .iter()
            .rposition(|entry| matches!(entry, OplogEntry::AgentInvocationSettled { .. }))
            .unwrap();
        assert!(
            mapping_index < settlement_index,
            "the Store-owned mint is part of the invocation drain"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
                .count(),
            1
        );
        assert!(
            entries
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Cancelled { .. }))
        );
        let token = fixture.disguise(1).await?.remove(0);
        let fixture = fixture.restart(deps).await?;
        assert_eq!(fixture.disguise(1).await?, vec![token]);
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_concurrent_commit_precedes_observation_and_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker).await?;
    let mut commit = fixture
        .executor
        .gate_before_next_oplog_commit(&fixture.worker.agent_id, |entry| {
            matches!(entry, OplogEntry::SecretStandInCreated { .. })
        })
        .await;
    let mut disguising = Box::pin(fixture.disguise(3));
    tokio::select! {
        _ = commit.entered() => {}
        result = &mut disguising => panic!("disguise returned before its mapping commit: {result:?}"),
    }
    assert!(futures::poll!(&mut disguising).is_pending());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(event) = events.recv().await {
                if let Ok(golem_common::model::AgentEvent::StdOut { bytes, .. }) =
                    golem_common::model::AgentEvent::try_from(event)
                    && String::from_utf8_lossy(&bytes).contains("disguise call completed")
                {
                    return;
                }
            }
            panic!("guest event stream ended while its commit was blocked");
        })
        .await
        .is_err(),
        "no individual call may complete before the shared mapping commit"
    );
    assert!(
        !fixture
            .executor
            .stored_oplog(&fixture.worker.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
    );
    commit.release();
    let tokens = disguising.await?;
    assert_eq!(tokens.len(), 3);
    assert!(
        tokens.iter().all(|token| token == &tokens[0]),
        "concurrent authorized calls share one committed token"
    );
    fixture.assert_history(1).await?;
    let owner_lookups = fixture.environments.environment_owner_calls();
    let fixture = fixture.restart(deps).await?;
    let saved = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?;
    assert_eq!(saved, Some(tokens[0].clone()));
    assert_eq!(
        fixture.environments.environment_owner_calls(),
        owner_lookups,
        "completed disguise replay performs no current authority lookup"
    );
    assert_eq!(fixture.disguise(1).await?, vec![tokens[0].clone()]);
    fixture.assert_history(1).await?;
    fixture
        .executor
        .queue_card_revocation(
            &fixture.worker.agent_id,
            fixture.authority.root_card_id().expect("fixture root card"),
        )
        .await?;
    let refused = fixture
        .disguise(1)
        .await
        .expect_err("live reuse must check hold again");
    assert!(refused.to_string().contains("HoldDenied"));
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_snapshot_callbacks_refuse_mints_and_reuse_committed_tokens(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = SecretDisguiseFixture::new(
        last_unique_id,
        deps,
        wasm,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let initial = crate::hot_update::wait_for_snapshot_after(
        &fixture.executor,
        &fixture.worker,
        OplogIndex::INITIAL,
    )
    .await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "check_disguise_during_snapshots",
            data_value!(),
        )
        .await?;
    crate::hot_update::wait_for_snapshot_after(&fixture.executor, &fixture.worker, initial).await?;
    fixture.assert_history(0).await?;
    let fixture = fixture.restart(deps).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker).await?;
    let saved = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?;
    assert_eq!(saved, None);
    assert_snapshot_recovery_loaded(&mut events).await;
    fixture.assert_history(0).await?;
    let token = fixture.disguise(1).await?.remove(0);
    let mint_index = fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await
        .iter()
        .position(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
        .map(|position| OplogIndex::from_u64(position as u64 + 1))
        .unwrap();
    crate::hot_update::wait_for_snapshot_after(&fixture.executor, &fixture.worker, mint_index)
        .await?;
    let fixture = fixture.restart(deps).await?;
    let mut events = fixture.executor.capture_output(&fixture.worker).await?;
    let saved = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?;
    assert_eq!(saved, Some(token.clone()));
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(fixture.disguise(1).await?, vec![token]);
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_snapshot_and_retained_suffix_preserve_the_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for restore_before_mint in [false, true] {
        let fixture = SecretDisguiseFixture::new(
            last_unique_id,
            deps,
            wasm,
            SnapshotPolicy::EveryNInvocation { count: 1 },
        )
        .await?;
        let initial_snapshot = crate::hot_update::wait_for_snapshot_after(
            &fixture.executor,
            &fixture.worker,
            OplogIndex::INITIAL,
        )
        .await?;
        let token = fixture.disguise(1).await?.remove(0);
        let mint_snapshot = crate::hot_update::wait_for_snapshot_after(
            &fixture.executor,
            &fixture.worker,
            initial_snapshot,
        )
        .await?;
        if restore_before_mint {
            fixture
                .executor
                .reject_automatic_snapshots(&fixture.worker.agent_id, [mint_snapshot])
                .await?;
        }
        let fixture = fixture.restart(deps).await?;
        let mut events = fixture.executor.capture_output(&fixture.worker).await?;
        let saved = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &fixture.agent,
                "saved_secret_stand_in",
                data_value!(),
            )
            .await?
            .into_typed::<Option<String>>()?;
        assert_snapshot_recovery_loaded(&mut events).await;
        assert_eq!(
            saved,
            Some(token.clone()),
            "snapshot memory or its replayed suffix restores the observed token"
        );
        assert_eq!(fixture.disguise(1).await?, vec![token]);
        fixture.assert_history(1).await?;
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_repairs_a_lost_end_using_the_committed_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let (entered, release) = fixture.executor.gate_next_oplog_function_end(
        &fixture.worker.agent_id,
        HostFunctionName::GolemSecretsDisguise,
        true,
    );
    let invocation = fixture.disguise(3);
    let lose_end = async {
        entered
            .await
            .expect("disguise reaches its End after committing the mapping");
        let mappings = fixture
            .executor
            .stored_oplog(&fixture.worker.agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::SecretStandInCreated { mapping, .. } => Some(mapping),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(mappings.len(), 1);
        let token = mappings[0].stand_in.clone();
        release.send(()).expect("the unrecorded End is still gated");
        token
    };
    let (tokens, committed_token) = tokio::join!(invocation, lose_end);
    assert_eq!(
        tokens?,
        vec![committed_token; 3],
        "repair must not mint a second token after the committed hint"
    );
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_restart_before_hint_commit_discards_the_pending_token(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let mut gate = fixture
        .executor
        .gate_before_next_oplog_commit(&fixture.worker.agent_id, |entry| {
            matches!(entry, OplogEntry::SecretStandInCreated { .. })
        })
        .await;
    let key = IdempotencyKey::fresh();
    fixture
        .executor
        .invoke_agent_with_key(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(3u32),
        )
        .await?;
    gate.entered().await;
    let OplogEntry::SecretStandInCreated { mapping, .. } = gate.entry() else {
        panic!("expected a pending mapping hint");
    };
    assert!(
        !fixture
            .executor
            .stored_oplog(&fixture.worker.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
    );
    gate.abort();
    let stopped = fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await
        .expect_err("the injected pre-commit storage failure stops the status actor");
    assert!(
        stopped
            .to_string()
            .contains("test checkpoint abandoned at executor shutdown"),
        "unexpected shutdown failure: {stopped:#}"
    );
    drop(gate);
    let fixture = fixture.restart(deps).await?;
    let results = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(3u32),
        )
        .await?
        .into_typed::<Vec<Result<String, String>>>()?;
    assert_eq!(results.len(), 3);
    let token = results[0].as_ref().unwrap();
    assert_ne!(
        token, &mapping.stand_in,
        "the uncommitted reservation was discarded with its Store"
    );
    assert_eq!(results, vec![Ok(token.clone()); 3]);
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_read_only_refuses_mint_but_reuses_a_committed_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let read_only = async || {
        fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &fixture.agent,
                "disguise_secret_read_only",
                data_value!(),
            )
            .await?
            .into_typed::<Vec<Result<String, String>>>()
    };
    let refused = read_only().await?;
    assert_eq!(refused.len(), 1);
    assert!(
        refused[0]
            .as_ref()
            .unwrap_err()
            .contains("StandInUnavailable")
    );
    fixture.assert_history(0).await?;
    let token = fixture.disguise(1).await?.remove(0);
    assert_eq!(read_only().await?, vec![Ok(token)]);
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_committed_end_replays_before_completion_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;
    let mut gate = fixture
        .executor
        .gate_next_call_end(&fixture.worker.agent_id, true)
        .await;
    let key = IdempotencyKey::fresh();
    fixture
        .executor
        .invoke_agent_with_key(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(1u32),
        )
        .await?;
    gate.entered().await;
    let start = gate.start_index();
    let entries = fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await;
    assert!(matches!(
        &entries[start.as_u64() as usize - 1],
        OplogEntry::Start {
            function_name: HostFunctionName::GolemSecretsDisguise,
            ..
        }
    ));
    assert!(entries.iter().any(
        |entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == start)
    ));
    assert!(!entries.iter().any(|entry| matches!(entry, OplogEntry::CompletionDelivered { start_index, .. } if *start_index == start)));
    let token = entries
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::SecretStandInCreated { mapping, .. } => Some(mapping.stand_in.clone()),
            _ => None,
        })
        .expect("the mapping is committed before End");
    let owner_lookups = fixture.environments.environment_owner_calls();
    gate.abort();
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    drop(gate);
    let fixture = fixture.restart(deps).await?;
    let result = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(1u32),
        )
        .await?
        .into_typed::<Vec<Result<String, String>>>()?;
    assert_eq!(result, vec![Ok(token)]);
    assert_eq!(
        fixture.environments.environment_owner_calls(),
        owner_lookups,
        "an End without delivery replays its recorded decision"
    );
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_refused_commit_publishes_no_token_or_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let mut commit = fixture
        .executor
        .gate_before_next_oplog_commit(&fixture.worker.agent_id, |entry| {
            matches!(entry, OplogEntry::SecretStandInCreated { .. })
        })
        .await;
    let mut disguising = Box::pin(fixture.disguise(3));
    tokio::select! {
        _ = commit.entered() => {}
        result = &mut disguising => panic!("disguise escaped its uncommitted hint: {result:?}"),
    }
    assert!(futures::poll!(&mut disguising).is_pending());
    golem_worker_executor_test_utils::take_agent_oplog_over_at_epoch(
        deps,
        &fixture.context,
        &fixture.worker,
        1,
    )
    .await?;
    commit.release();
    let error = tokio::time::timeout(Duration::from_secs(20), disguising)
        .await?
        .expect_err("a refused mapping commit must not return a token");
    let error = format!("{error:#}");
    assert!(
        error.contains("ShardingNotReady") || error.contains("Sharding not ready"),
        "{error}"
    );
    let entries = fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await;
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. })),
        "the refused mapping is not recoverable"
    );
    assert_eq!(fixture.environments.agent_secret_revision_calls(), 0);
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.executor.worker_is_cached(&fixture.worker).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let assigned = fixture
        .executor
        .client
        .clone()
        .assign_shards(
            golem_api_grpc::proto::golem::workerexecutor::v1::AssignShardsRequest {
                shard_epochs: vec![
                    golem_api_grpc::proto::golem::shardmanager::ShardEpochEntry {
                        shard_id: Some(golem_api_grpc::proto::golem::shardmanager::ShardId {
                            value: 0,
                        }),
                        epoch: 1,
                    },
                ],
                number_of_shards: 1,
                revision: 1,
                incarnation_id: "5eed0000-0000-4000-8000-000000000001".into(),
                executor_count: 1,
            },
        )
        .await?
        .into_inner();
    assert!(matches!(assigned.result, Some(golem_api_grpc::proto::golem::workerexecutor::v1::assign_shards_response::Result::Success(_))), "{assigned:?}");
    let recovered = fixture.disguise(3).await?;
    assert_eq!(recovered, vec![recovered[0].clone(); 3]);
    fixture.assert_history(1).await?;
    Ok(())
}

#[test]
#[timeout("5m")]
async fn secret_disguise_fork_keeps_historical_holder_and_mints_a_fork_token(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for snapshots in [false, true] {
        let fixture = SecretDisguiseFixture::new(
            last_unique_id,
            deps,
            wasm,
            if snapshots {
                SnapshotPolicy::EveryNInvocation { count: 1 }
            } else {
                SnapshotPolicy::Disabled
            },
        )
        .await?;
        let source_token = fixture.disguise(1).await?.remove(0);
        fixture.assert_history(1).await?;
        if snapshots {
            let hint = fixture
                .executor
                .stored_oplog(&fixture.worker.agent_id)
                .await
                .iter()
                .position(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
                .unwrap();
            crate::hot_update::wait_for_snapshot_after(
                &fixture.executor,
                &fixture.worker,
                OplogIndex::from_u64(hint as u64 + 1),
            )
            .await?;
        }
        let cutoff = fixture.executor.oplog_max_index(&fixture.worker).await?;
        let fork = fixture
            .executor
            .fork_worker(&fixture.worker, cutoff)
            .await?;
        let mut events = fixture.executor.capture_output(&fork).await?;
        let historical = crate::agent::invoke_and_await_agent_by_id(
            &fixture.executor,
            &fixture.component,
            &fork,
            None,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?;
        assert_eq!(
            historical,
            Some(source_token.clone()),
            "copied completed calls deliver the source token without request divergence"
        );
        if snapshots {
            assert_snapshot_recovery_loaded(&mut events).await;
        }
        let fresh = crate::agent::invoke_and_await_agent_by_id(
            &fixture.executor,
            &fixture.component,
            &fork,
            None,
            "disguise_secret_results",
            data_value!(1u32),
        )
        .await?
        .into_typed::<Vec<Result<String, String>>>()?;
        let fresh = fresh
            .into_iter()
            .next()
            .unwrap()
            .map_err(anyhow::Error::msg)?;
        assert_ne!(
            fresh, source_token,
            "a live fork disguise cannot reuse its source holder's token"
        );
        fixture
            .executor
            .wait_for_status(&fork, AgentStatus::Idle, Duration::from_secs(20))
            .await?;
        let mappings = fixture
            .executor
            .stored_oplog(&fork.agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::SecretStandInCreated { mapping, .. } => Some(mapping),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].holder, fixture.worker.agent_id);
        assert_eq!(mappings[0].stand_in, source_token);
        assert_eq!(mappings[1].holder, fork.agent_id);
        assert_eq!(mappings[1].stand_in, fresh);
        assert_eq!(
            mappings[0].identity, mappings[1].identity,
            "forking changes the holder, not the secret owner"
        );
        let fixture = fixture.restart(deps).await?;
        let (checked, completed) = tokio::sync::oneshot::channel();
        let environments = fixture.environments.clone();
        fixture.executor.probe_next_instance_preparation(
        &fork.agent_id,
        |_| Box::pin(async { Ok(()) }),
        move |store| Box::pin(async move {
            use golem_worker_executor::durable_host::{
                DurableWorkerCtxView, SecretEgressOperation, SecretEgressResolution,
                SecretEgressSource, resolve_secret,
            };
            use golem_common::model::oplog::payload::types::SecretEgressError;

            store.run_concurrent(async move |accessor| {
                let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
                let owners_before = environments.environment_owner_calls();
                for token in [source_token, format!("golem_secret_{}", "00".repeat(32)), "not-a-token".into()] {
                    assert_eq!(
                        resolve_secret(&accessor, SecretEgressSource::StandIn(&token), SecretEgressOperation::<()>::Disguise).await?,
                        Err(SecretEgressError::StandInUnavailable),
                        "a reconstructed live fork must refuse inherited, forged and malformed tokens"
                    );
                    assert_eq!(
                        resolve_secret(&accessor, SecretEgressSource::StandIn(&token), SecretEgressOperation::HostClient {
                            destination: golem_common::model::card::network_target::http_target("https://api.example.com").unwrap().into(),
                            location: (),
                        }).await?,
                        Err(SecretEgressError::StandInUnavailable),
                    );
                }
                assert_eq!(environments.environment_owner_calls(), owners_before,
                    "token refusal precedes owner lookup for both operations");
                assert_eq!(
                    resolve_secret(&accessor, SecretEgressSource::StandIn(&fresh), SecretEgressOperation::<()>::Disguise).await?,
                    Ok(SecretEgressResolution::Disguise),
                    "the fork's newly authorized token resolves after another real restart"
                );
                assert_eq!(environments.environment_owner_calls(), owners_before + 1);
                Ok::<_, WorkerExecutorError>(())
            }).await.map_err(|error| WorkerExecutorError::runtime(format!("fork resolver probe failed: {error}")))??;
            checked.send(()).unwrap();
            Ok(())
        }),
    );
        crate::agent::invoke_and_await_agent_by_id(
            &fixture.executor,
            &fixture.component,
            &fork,
            None,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(10), completed)
            .await
            .map_err(|_| {
                anyhow::anyhow!("fork reconstruction did not run the armed resolver probe")
            })??;
        assert_eq!(fixture.environments.agent_secret_revision_calls(), 0);
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_revert_before_mint_forgets_the_old_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;
    fixture.assert_history(0).await?;
    let before_mint = fixture.executor.oplog_max_index(&fixture.worker).await?;
    let original = fixture.disguise(1).await?.remove(0);
    fixture.assert_history(1).await?;
    fixture
        .executor
        .revert(
            &fixture.worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: before_mint,
            }),
        )
        .await?;
    let fixture = fixture.restart(deps).await?;
    let replacement = fixture.disguise(1).await?.remove(0);
    assert_ne!(
        replacement, original,
        "a reverted mapping must not seed the reconstructed Store"
    );
    assert_eq!(fixture.disguise(1).await?, vec![replacement]);
    fixture.assert_history(2).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn secret_disguise_public_history_redacts_tokens_and_retained_hint_repairs_the_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        SecretDisguiseFixture::new(last_unique_id, deps, wasm, SnapshotPolicy::Disabled).await?;
    let token = fixture.disguise(1).await?.remove(0);
    fixture.assert_history(1).await?;
    let fixture = fixture.restart(deps).await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;
    let history = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    let starts = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::secrets::disguise::disguise" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    let direct = history
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::SecretStandInCreated(_) => true,
            PublicOplogEntry::End(end) => starts.contains(&end.start_index),
            _ => false,
        })
        .collect::<Vec<_>>();
    assert_eq!(direct.len(), 2);
    let rendered = serde_json::to_string(&direct)?;
    assert!(!rendered.contains(&token));
    assert!(rendered.contains("‹secret secretPath›"));
    assert!(!serde_json::to_string(&history)?.contains("never-disguised-plaintext"));
    for query in [
        "secretstandincreated",
        "secret-stand-in-created",
        "secret:secretPath",
    ] {
        let found = fixture
            .executor
            .search_oplog(&fixture.worker, query)
            .await?;
        assert!(
            found
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::SecretStandInCreated(_)))
        );
        assert!(!serde_json::to_string(&found)?.contains(&token));
    }
    // The fixture deliberately returns the token as ordinary guest data. Only the dedicated
    // hint and host result are redacted; general string scanning belongs to the transport.
    let token_matches = fixture
        .executor
        .search_oplog(&fixture.worker, &token)
        .await?;
    assert!(token_matches.iter().all(|found| {
        !direct
            .iter()
            .any(|entry| entry.oplog_index == found.oplog_index)
    }));
    let hint = history
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::SecretStandInCreated(_)))
        .unwrap()
        .oplog_index;
    fixture
        .executor
        .revert(
            &fixture.worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: hint,
            }),
        )
        .await?;
    let fixture = fixture.restart(deps).await?;
    assert_eq!(fixture.disguise(1).await?, vec![token]);
    let mappings = fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await
        .into_iter()
        .filter(|entry| matches!(entry, OplogEntry::SecretStandInCreated { .. }))
        .count();
    assert_eq!(
        mappings, 1,
        "the retained hint repairs the incomplete call without reminting"
    );
    assert_eq!(fixture.environments.agent_secret_revision_calls(), 0);
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn golem_host_agent_operations_are_typed_default_deny_and_allow_when_granted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;

    let denied_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("gated-host-api-denied")
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission("agent(?agent) @ * : view : *")
                    .expect("valid self-view permission"),
            );
        })
        .store()
        .await?;
    let denied_agent = agent_key!("GolemHostApi", "host-operation-denied");
    configure_scope_card_root(&authority, &denied_component, &denied_agent)?;
    let denied_agent_id = executor
        .start_agent(&denied_component.id, denied_agent.clone())
        .await?;

    let denied_get_next = executor
        .invoke_and_await_agent(
            &denied_component,
            &denied_agent,
            "get_agents_next_result",
            data_value!("GolemHostApi"),
        )
        .await?
        .into_typed::<Result<u64, String>>()?;
    assert!(
        denied_get_next.is_err(),
        "get-next must return a typed denial"
    );
    let denied_self_metadata = executor
        .invoke_and_await_agent(
            &denied_component,
            &denied_agent,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(
        denied_self_metadata,
        Ok(denied_agent_id.agent_id.to_string())
    );
    let denied_lookup = executor
        .invoke_and_await_agent(
            &denied_component,
            &denied_agent,
            "lookup_agent_id_result",
            data_value!("GolemHostApi", "other"),
        )
        .await?
        .into_typed::<Result<bool, String>>()?;
    assert!(
        denied_lookup
            .as_ref()
            .is_err_and(|error| error.contains("Denied")),
        "agent ID lookup must return a typed denial, got {denied_lookup:?}"
    );
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let workers_before_denied_fork = executor
        .get_running_workers_metadata(&denied_component.environment_id, &agent_type, None)
        .await?
        .len();
    let denied_fork = executor
        .invoke_and_await_agent(
            &denied_component,
            &denied_agent,
            "self_fork_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(denied_fork.is_err(), "fork must return a typed denial");
    assert_eq!(
        executor
            .get_running_workers_metadata(&denied_component.environment_id, &agent_type, None)
            .await?
            .len(),
        workers_before_denied_fork,
        "fork authorization must run before creating the forked agent"
    );

    let allowed_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("gated-host-api-allowed")
        .without_default_host_permissions("GolemHostApi")
        .try_update_agent_provision_config("GolemHostApi", |config| {
            for grant in [
                "agent(?env/*/*) @ * : view : *",
                "agent(?agent) @ * : fork :",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let allowed_agent = agent_key!("GolemHostApi", "host-operation-allowed");
    configure_scope_card_root(&authority, &allowed_component, &allowed_agent)?;
    let allowed_agent_id = executor
        .start_agent(&allowed_component.id, allowed_agent.clone())
        .await?;

    assert!(
        executor
            .invoke_and_await_agent(
                &allowed_component,
                &allowed_agent,
                "get_agents_next_result",
                data_value!("GolemHostApi"),
            )
            .await?
            .into_typed::<Result<u64, String>>()?
            .is_ok()
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &allowed_component,
                &allowed_agent,
                "get_self_metadata_result",
                data_value!(),
            )
            .await?
            .into_typed::<Result<String, String>>()?,
        Ok(allowed_agent_id.agent_id.to_string())
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &allowed_component,
                &allowed_agent,
                "lookup_agent_id_result",
                data_value!("GolemHostApi", "host-operation-allowed"),
            )
            .await?
            .into_typed::<Result<bool, String>>()?,
        Ok(true)
    );
    let allowed_fork = executor
        .invoke_and_await_agent(
            &allowed_component,
            &allowed_agent,
            "self_fork_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        !allowed_fork
            .as_ref()
            .is_err_and(|error| error.contains("PermissionDenied")),
        "fork grant must pass authorization: {allowed_fork:?}"
    );
    Ok(())
}

async fn assert_environment_observes_revocation_at_the_next_host_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    p3: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Environment")
        .store()
        .await?;
    let agent = agent_key!(
        "Environment",
        if p3 {
            "p3-revocation-boundary"
        } else {
            "p2-revocation-boundary"
        }
    );
    let root_card_id = configure_scope_card_root(&authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(release.clone(), p3);

    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "get_environment_after_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    authority.revoke();
    executor
        .queue_card_revocation(&worker.agent_id, root_card_id)
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    let environment = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "get_environment_after_promise",
            params,
        )
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?
        .map_err(anyhow::Error::msg)?;
    for metadata_name in [
        "GOLEM_AGENT_ID",
        "GOLEM_AGENT_KEY",
        "GOLEM_AGENT_TYPE",
        "GOLEM_COMPONENT_REVISION",
    ] {
        assert!(
            environment.iter().all(|(name, _)| name != metadata_name),
            "revoked environment authority for {metadata_name} must disappear at the next host boundary"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p2_and_p3_environment_observe_revocation_at_the_next_host_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_environment_observes_revocation_at_the_next_host_boundary(
        last_unique_id,
        deps,
        host_api_tests,
        false,
    )
    .await?;
    assert_environment_observes_revocation_at_the_next_host_boundary(
        last_unique_id,
        deps,
        host_api_tests,
        true,
    )
    .await
}

async fn assert_environment_replay_uses_the_recorded_filtered_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    p3: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Environment")
        .store()
        .await?;
    let agent = agent_key!(
        "Environment",
        if p3 {
            "p3-environment-replay"
        } else {
            "p2-environment-replay"
        }
    );
    configure_scope_card_root(&authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(release.clone(), p3);

    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "get_environment_before_promise",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    executor.check_oplog_is_queryable(&worker).await?;
    authority.revoke();
    drop(executor);

    let executor = start_scope_card_executor(deps, &context, authority).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    let environment = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "get_environment_before_promise",
            params,
        )
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?
        .map_err(anyhow::Error::msg)?;
    for metadata_name in [
        "GOLEM_AGENT_ID",
        "GOLEM_AGENT_KEY",
        "GOLEM_AGENT_TYPE",
        "GOLEM_COMPONENT_REVISION",
    ] {
        assert!(
            environment.iter().any(|(name, _)| name == metadata_name),
            "replay must return the {metadata_name} value recorded before revocation"
        );
    }
    assert!(
        environment
            .iter()
            .any(|(name, value)| name == "GOLEM_AGENT_ID" && value == &worker.agent_id.to_string()),
        "replay must return the expected GOLEM_AGENT_ID value"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p2_and_p3_environment_replay_uses_the_recorded_filtered_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_environment_replay_uses_the_recorded_filtered_result(
        last_unique_id,
        deps,
        host_api_tests,
        false,
    )
    .await?;
    assert_environment_replay_uses_the_recorded_filtered_result(
        last_unique_id,
        deps,
        host_api_tests,
        true,
    )
    .await
}

mod dns_records;
mod moonbit;
mod socket_policy;
mod unreadable_card_replay;

const CARD_LIVENESS_FUNCTION: &str = "golem::permissions::types::card-liveness";

async fn start_card_handle_agent(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
) -> anyhow::Result<(
    golem_common::model::component::ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.extend(scope_card_initial_permissions());
            positive.push(parse_polymorphic_permission("card(*) @ * : revoke : *").unwrap());
            positive.push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("ScopeCardAgent", agent_name);
    configure_scope_card_root(authority, &component, &agent)?;
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    Ok((component, agent, worker))
}

async fn use_kept_child(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<Vec<String>> {
    executor
        .invoke_and_await_agent(component, agent, "use_kept_child", data_value!())
        .await?
        .into_typed::<Vec<String>>()
}

fn count_starts(oplog: &[PublicOplogEntryWithIndex], function_name: &str) -> usize {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == function_name
            )
        })
        .count()
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn cached_child_handle_reports_its_self_revoked_card_before_and_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "self-revoked-handle-holder",
    )
    .await?;
    let (parent_id, child_id) = executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId)>()?;
    assert_ne!(parent_id, child_id);
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["ok", "ok"],
        "a live child handle must be usable"
    );

    // The parent's subtree is the parent, the kept child and the grandchild that the first use
    // derived.
    let revoked = executor
        .invoke_and_await_agent(&component, &holder, "revoke_kept_parent", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(revoked, 3);
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-revoked", "card-revoked"],
        "the cached handle of a child revoked by the parent's cascade must report card-revoked"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-revoked", "card-revoked"],
        "the recreated handle must keep reporting its revoked card after replay"
    );

    let target = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("ScopeCardAgent", "self-revoked-handle-target"),
    );
    let install = executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "install_kept_child",
            data_value!(target.agent_id),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        install, "card-revoked",
        "installing a revoked card must fail before the transfer starts"
    );

    let oplog = executor
        .get_oplog(&holder_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        count_starts(&oplog, "golem::permissions::wallet::install-card-transfer"),
        0,
        "a refused install must not start a transfer"
    );
    // Every operation on a persistent handle records one liveness check: keeping the cards
    // inspects the template and the parent, derives from the parent and reads both ids, each of
    // the three uses inspects and derives from the child, and the install checks the child.
    assert_eq!(count_starts(&oplog, CARD_LIVENESS_FUNCTION), 12);
    executor.check_oplog_is_queryable(&holder_worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn received_card_replays_its_recorded_liveness_after_an_external_revocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, sender, _sender_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "received-card-sender",
    )
    .await?;
    let receiver_name = "received-card-receiver";
    let receiver = agent_key!("ScopeCardAgent", receiver_name);
    let receiver_worker = executor
        .start_agent(&component.id, receiver.clone())
        .await?;

    let received = executor
        .invoke_and_await_agent(
            &component,
            &sender,
            "send_derived_card",
            data_value!(receiver_name),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(received, vec!["ok", "ok"]);

    authority.revoke_runtime_cards_externally();
    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;

    // Reconstructing the receiver replays its use of the received card against the recorded
    // liveness. A registry lookup during replay would now report the card revoked, so the
    // replayed invocation would diverge from its recorded result.
    let wallet_cards = executor
        .invoke_and_await_agent(&component, &receiver, "wallet_card_count", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(wallet_cards, 1);
    let oplog = executor
        .get_oplog(&receiver_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_starts(&oplog, CARD_LIVENESS_FUNCTION), 2);
    executor.check_oplog_is_queryable(&receiver_worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn externally_revoked_cached_handle_returns_typed_errors_and_its_accessors_trap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "externally-revoked-handle-holder",
    )
    .await?;
    let (_, child_id) = executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId)>()?;
    let kept_id = executor
        .invoke_and_await_agent(&component, &holder, "kept_child_id", data_value!())
        .await?
        .into_typed::<SchemaCardId>()?;
    assert_eq!(kept_id, child_id);

    authority.revoke_runtime_cards_externally();
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-revoked", "card-revoked"],
        "a revocation that no holder was notified of must reach the cached handle"
    );
    let accessor = executor
        .invoke_and_await_agent(&component, &holder, "kept_child_id", data_value!())
        .await;
    let error = format!(
        "{:?}",
        accessor.expect_err("the id accessor of a revoked card must trap")
    );
    assert!(
        normalized_error_contains(&error, "cardrevoked"),
        "the accessor trap must name the revocation: {error}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn derive_from_a_card_revoked_after_its_liveness_check_records_a_typed_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "late-revoked-derive-parent-holder",
    )
    .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId)>()?;
    let created_before = authority.create_card_count.load(Ordering::SeqCst);

    // The inspection and the derive each check the child's liveness; the card service then revokes
    // the child, so it refuses the derived card although the derive saw a live parent.
    authority.revoke_runtime_cards_after_checks(2);
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["ok", "card-revoked"],
        "a parent revoked between the liveness check and the creation must give card-revoked"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before + 1,
        "a refused creation must be recorded, not retried"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-revoked", "card-revoked"],
        "replay must return the recorded refusal"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before + 1,
        "replay of a recorded refusal must not create the card again"
    );
    let oplog = executor
        .get_oplog(&holder_worker, OplogIndex::INITIAL)
        .await?;
    let derived_cards = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::CardDerived(_)))
        .count();
    assert_eq!(
        derived_cards, 2,
        "the kept parent and child are audited; the refused derive adds no audit"
    );
    executor.check_oplog_is_queryable(&holder_worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn derive_from_a_card_that_expires_before_its_creation_records_card_expired(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "late-expired-derive-parent-holder",
    )
    .await?;
    let (_, child_id) = executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(Some("PT5S".to_string())),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId)>()?;
    let child_expires_at = authority
        .card(CardId(child_id.uuid))
        .and_then(|child| child.expires_at())
        .ok_or_else(|| anyhow::anyhow!("the kept child has no expiry"))?;

    // The derive checks the liveness of the child while it is live, and the card service creates
    // the derived card only after the child expired. The card service reports the expired parent
    // as revoked.
    let mut create_gate = authority.gate_create_card();
    let derive = executor.invoke_and_await_agent(
        &component,
        &holder,
        "derive_from_kept_child",
        data_value!(Some("PT1S".to_string())),
    );
    let expire_during_creation = async {
        create_gate.entered().await?;
        let remaining =
            Duration::try_from(child_expires_at - jiff::Timestamp::now()).unwrap_or_default();
        tokio::time::sleep(remaining + Duration::from_millis(500)).await;
        create_gate.release();
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, ()) = tokio::try_join!(derive, expire_during_creation)?;
    assert_eq!(
        outcome.into_typed::<String>()?,
        "card-expired",
        "a parent that expires between the liveness check and the creation must give card-expired"
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-expired", "card-expired"],
        "reconstruction must replay the recorded refusal"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_refused_repair_that_fails_after_revoking_its_card_settles_with_card_revoked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "refused-repair-holder",
    )
    .await?;
    let root_card_id = authority
        .root_card_id()
        .ok_or_else(|| anyhow::anyhow!("the scope-card root is not configured"))?;
    // The parent does not descend from the root, so revoking the root takes the card:derive
    // authority of the agent and leaves the parent live.
    let parent = unparented_card("inspect");
    let parent_id = parent.card_id();
    authority.add_card(parent.clone());
    executor
        .queue_card_install(&holder_worker.agent_id, parent)
        .await?;
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &holder,
                "has_card",
                data_value!(SchemaCardId::from(parent_id.0))
            )
            .await?
            .into_typed::<bool>()?
    );
    let owner = executor
        .active_agent(&holder_worker)
        .await
        .ok_or_else(|| anyhow::anyhow!("the holder is not active"))?;
    let created_before = authority.create_card_count.load(Ordering::SeqCst);
    let revoked_before = authority.revoke_card_count();

    // The creation fails after the card service created the card, so the call is repaired. The
    // repair is refused because the agent lost card:derive; it revokes the created card and fails
    // before it records the refusal. The agent gets card:derive back before the next repair.
    authority.failing_creations.store(1, Ordering::SeqCst);
    authority.failing_revocations.store(1, Ordering::SeqCst);
    let mut create_gate = authority.gate_create_card();
    let mut revoke_gate = authority.gate_revoke_card();
    let derive = executor.invoke_and_await_agent(
        &component,
        &holder,
        "derive_from_wallet_card",
        data_value!(SchemaCardId::from(parent_id.0)),
    );
    let change_authority_between_attempts = async {
        create_gate.entered().await?;
        let card_ids = [root_card_id];
        let primary = owner.primary();
        let revoke_root = primary.queue_card_revocations(&card_ids);
        tokio::pin!(revoke_root);
        let _ = futures::poll!(&mut revoke_root);
        create_gate.release();
        revoke_root.await?;

        revoke_gate.entered().await?;
        let derive_authority = unparented_card("derive");
        authority.add_card(derive_authority.clone());
        executor
            .queue_card_install(&holder_worker.agent_id, derive_authority)
            .await?;
        revoke_gate.release();
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, ()) = tokio::try_join!(derive, change_authority_between_attempts)?;
    assert_eq!(
        outcome.into_typed::<String>()?,
        "card-revoked",
        "a card revoked by a refused repair can never be created again, so the next repair \
         must settle the refusal"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before + 2,
        "the first attempt and the authorized repair each try to create the card"
    );
    assert_eq!(
        authority.revoke_card_count(),
        revoked_before + 1,
        "only the refused repair revokes the card"
    );

    drop(owner);
    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &holder,
                "has_card",
                data_value!(SchemaCardId::from(parent_id.0))
            )
            .await?
            .into_typed::<bool>()?,
        "reconstruction must replay the recorded refusal"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before + 2,
        "replay of the recorded refusal must not create the card again"
    );
    Ok(())
}

/// A concrete card without parents that grants the card `verb`.
fn unparented_card(verb: &str) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("card", "*", "*", verb, "*").expect("valid card grant"),
        ],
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
#[timeout("3m")]
#[tracing::instrument]
async fn cached_handle_reports_card_expired_after_its_lifespan(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "expiring-handle-holder",
    )
    .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(Some("PT10S".to_string())),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId)>()?;
    // An indefinite child would outlive the expiring child, so the derive is refused with
    // card-expired even while the child is live; the inspection tells the two states apart.
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["ok", "card-expired"]
    );

    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-expired", "card-expired"]
    );

    drop(executor);
    let executor = start_scope_card_executor(deps, &context, authority.clone()).await?;
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-expired", "card-expired"]
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn derived_templates_bind_to_the_install_target_and_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor =
        moonbit::start_local_card_transfer_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.extend(scope_card_initial_permissions());
            grants.push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
            grants
                .push(parse_polymorphic_permission("env(*/*/*/*/*) @ * : read : GOL905").unwrap());
            grants.push(env_permission("GOL905_SCOPED"));
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "template-deriver");
    let target = agent_key!("ScopeCardAgent", "template-recipient");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let mut results = Vec::new();
    for source in ["concrete", "template", "wallet"] {
        let key = IdempotencyKey::fresh();
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller,
                &key,
                "derive_and_install_template",
                data_value!(target_worker.agent_id, source.to_string()),
            )
            .await?
            .into_typed::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>()?;
        for (name, passed) in &result.2 {
            assert!(passed, "{source}: {name}");
        }
        results.push((source.to_string(), key, result));
    }
    let installed = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>()?;
    assert_eq!(installed.len(), 3);
    for (_, _, (_, template_id, _)) in &results {
        let (_, parents, owner) = installed
            .iter()
            .find(|(_, parents, _)| parents == &vec![template_id.clone()])
            .expect("installation creates a concrete child of the derived template");
        assert_eq!(parents, &vec![template_id.clone()]);
        assert!(
            owner.ends_with(&format!("/{}", target_worker.agent_id)),
            "slot did not bind to B: {owner}"
        );
        assert!(
            !owner.ends_with(&format!("/{}", caller_worker.agent_id)),
            "slot bound to caller A"
        );
    }
    let creates = authority.create_card_count.load(Ordering::SeqCst);
    let audit = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let derived = audit
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::CardDerived(card) => Some((card.card_id, card.parent_ids.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (_, _, (parent, child, _)) in &results {
        assert!(derived.iter().any(|(id, parents)| id.0 == child.uuid
            && parents.iter().map(|id| id.0).collect::<Vec<_>>() == vec![parent.uuid]));
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor =
        moonbit::start_local_card_transfer_executor(deps, &context, authority.clone()).await?;
    for (source, key, expected) in results {
        let actual = executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller,
                &key,
                "derive_and_install_template",
                data_value!(target_worker.agent_id, source),
            )
            .await?
            .into_typed::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>()?;
        assert_eq!(actual, expected);
    }
    let restored = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>()?;
    assert_eq!(restored, installed);
    // A fresh call forces reconstruction of the caller, rather than only reading cached results.
    executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?;
    assert_eq!(authority.create_card_count.load(Ordering::SeqCst), creates);
    let replayed = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let replayed_derived = replayed
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::CardDerived(card) => Some((card.card_id, card.parent_ids.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed_derived, derived);
    let target_audit = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    for (id, _, _) in installed {
        assert_eq!(
            target_audit
                .iter()
                .filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::CardTransferred(card) if card.installed_card_id.0 == id.uuid
                ))
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn template_transfer_repaired_after_its_derived_child_reuses_the_child(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor =
        moonbit::start_local_card_transfer_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.extend(scope_card_initial_permissions());
            grants.push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
            grants
                .push(parse_polymorphic_permission("env(*/*/*/*/*) @ * : read : GOL905").unwrap());
            grants.push(env_permission("GOL905_SCOPED"));
        })
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "repaired-template-deriver");
    let target = agent_key!("ScopeCardAgent", "repaired-template-recipient");
    configure_scope_card_root(&authority, &component, &caller)?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    // The transfer commits the CardDerived of its installed child, and the crash comes before
    // its queued retry payload is appended.
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_source_transfer_queued_append(&caller_worker.agent_id)
        .await;
    executor
        .invoke_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_and_install_template",
            data_value!(target_worker.agent_id, "template".to_string()),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
    let created_before_crash = authority.create_card_count.load(Ordering::SeqCst);
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor =
        moonbit::start_local_card_transfer_executor(deps, &context, authority.clone()).await?;
    let (_, _, checks) = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "derive_and_install_template",
            data_value!(target_worker.agent_id, "template".to_string()),
        )
        .await?
        .into_typed::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>()?;
    for (name, passed) in &checks {
        assert!(passed, "{name}");
    }
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before_crash,
        "the repaired transfer must reuse the installed child that its CardDerived recorded"
    );

    let entries = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(params.event, PublicQueuedCardEvent::TransferStarted(_))
            ))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::CardTransferConfirmed(_)))
            .count(),
        1
    );
    let installed = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>()?;
    assert_eq!(installed.len(), 1);
    Ok(())
}

/// A type-wide owner grant matches the agent's type from its `Create` entry, never from its ID or
/// its key: it covers an agent of the type created without a key and a fork of it, and a grant
/// for another type covers neither.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_type_wide_grant_covers_an_unkeyed_agent_and_its_fork_and_no_other_type(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let card_authority = authority.clone();
    let executor = crate::fork::start_with_local_resume_and(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new(move || {
                Arc::new(ScopeCardService {
                    authority: card_authority.clone(),
                })
            })),
            ..TestExecutorOverrides::agent_sockets_enabled()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .try_update_agent_provision_config("FileSystem", |config| {
            for grant in [
                "filesystem(?component/FileSystem(*)) @ * : write : /typed.txt",
                "filesystem(?component/GolemHostApi(*)) @ * : write : /other-type.txt",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant)?);
            }
            Ok::<_, golem_common::model::card::CardParseError>(())
        })?
        .store()
        .await?;
    let constructor = agent_key!("FileSystem", "type-wide");
    configure_scope_card_root(&authority, &component, &constructor)?;
    let unkeyed = crate::agent::create_unkeyed_agent(&executor, &component, &constructor).await?;
    let write = async |agent: &OwnedAgentId, path: &str| -> anyhow::Result<Result<(), String>> {
        crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            agent,
            None,
            "write_file",
            data_value!(path, "written"),
        )
        .await?
        .into_typed::<Result<(), String>>()
    };

    assert_eq!(write(&unkeyed, "/typed.txt").await?, Ok(()));
    let cutoff = executor.oplog_max_index(&unkeyed).await?;
    let fork = executor.fork_worker(&unkeyed, cutoff).await?;
    assert_eq!(
        executor.get_worker_metadata(&fork).await?.canonical_key,
        None
    );
    for agent in [&unkeyed, &fork] {
        assert_eq!(write(agent, "/typed.txt").await?, Ok(()), "{agent}");
        let denied = write(agent, "/other-type.txt").await?;
        assert!(
            denied
                .as_ref()
                .is_err_and(|error| error.contains("not permitted")),
            "{agent}: {denied:?}"
        );
        assert!(
            executor
                .get_file_contents(agent, "/other-type.txt")
                .await
                .is_err(),
            "{agent}"
        );
    }
    Ok(())
}
