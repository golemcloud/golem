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
use crate::agent::{invoke_and_await_agent_by_id, keyed_agent_id};
use crate::fork::start_with_local_resume_and;
use crate::instance_layer::{
    ToolActivation, initialize_entity, invoke_entity_method, middleware_activation,
    owner_component_metadata, run_synchronous_entity_invocation,
};
use crate::non_serial::rust_guest_test;
use crate::revert_replay_tail::settled_oplog;
use crate::tool_discovery::deployment_state;
use async_trait::async_trait;
use golem_worker_executor_test_utils::assert_snapshot_recovery_loaded;

use crate::rdbms_guest::{Statement, StatementAction};
use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
use golem_api_grpc::proto::golem::worker::AgentInvocationMode;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AssignShardsRequest, assign_shards_response,
};
use golem_common::base_model::oplog::QueuedCardEvent;
use golem_common::base_model::oplog::secret::SecretStandInMapping;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentMode, ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget,
};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::card::network_target::http_target;
use golem_common::model::card::{
    Card, CardId, CardManagedBy, CardManagedByRuntimeDerived, PolymorphicCard,
    PolymorphicPermissionPattern, StoredCard, parse_permission_fields,
    parse_polymorphic_permission,
};
use golem_common::model::component::{
    AgentTypeProvisionConfigCreation, ComponentDto, ComponentId, ComponentRevision,
};
use golem_common::model::entity::{
    AgentEntity, ExecutableTarget, FilesystemCapability, ToolMiddlewareName,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::{
    PublicRpcResponse, PublicSecretDisguised, SecretEgressError,
};
use golem_common::model::oplog::types::{SerializableP3SocketErrorCode, SerializableRpcError};
use golem_common::model::oplog::{
    HostRequest, HostRequestBlobStoreWriteData, HostRequestGolemRpcCreate,
    HostRequestGolemRpcInvoke, HostRequestGolemRpcScheduledInvocation, HostRequestKVBucket,
    HostRequestKVBucketAndKey, HostRequestKVBucketAndKeySizePairs, HostRequestKVBucketAndKeys,
    HostRequestKVBucketKeyAndSize, HostRequestKVCacheKey, HostRequestKVCacheKeyValueAndTtl,
    HostResponse, HostResponseFileSystemStat, HostResponseGolemRpcCreate,
    HostResponseGolemRpcCreated, HostResponseGolemRpcInvocationAccepted, HostResponseKVDelete,
    HostResponseKVGet, HostResponseKVGetMany, HostResponseKVKeys, HostResponseKVUnit,
    HostResponseP3FileSystemStat, HostResponseP3FileSystemWriteAdmission,
    HostResponseP3SocketsTcpConnect, HostResponsePermissionCheck, HostResponseSecretRevealed,
    OplogEntry, OplogIndex, PublicAgentInvocation, PublicAgentInvocationResult, PublicOplogEntry,
    PublicOplogEntryWithIndex, PublicQueuedCardEvent, PublicSnapshotData,
};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentId, AgentInvocationResult, AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId,
    PendingCardEventRef, PromiseId, RecordedInvocationResult,
};
use golem_common::schema::schema_value::{SecretOwner, SecretValuePayload};
use golem_common::schema::{
    FromSchema, IntoSchema, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    build_input_record,
};
use golem_common::{agent_key, data_value};
use golem_schema::model::CardId as SchemaCardId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobStorageNamespace, ExistsResult, NormalizedBlobPath,
};
use golem_test_framework::components::rdb::docker_ignite::DockerIgniteRdb;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{
    CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, UpdateCounts, WorkerLogEventStream,
    assert_pending_for, poll_until, within,
};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::durable_host::{
    DurableWorkerCtxView, SecretEgressOperation, SecretEgressResolution, SecretEgressSource,
    resolve_secret,
};
use golem_worker_executor::services::card::{
    CardRevokeResult, CardService, CardState, RuntimeCardCreation,
};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::oplog::retention::OplogRetention;
use golem_worker_executor::services::oplog::{OplogOps, TEST_READ};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::workerctx::WorkerCtx;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    AgentInitializationEnqueueGateHandle, BlobStorageDecorator, BlobStorageInner,
    ComponentServiceOutage, LastUniqueId, PrecompiledComponent, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, WrappedBlobStorage,
    assert_worker_error, force_oplog_retained_start, initial_card, registry_test_card,
    start_with_overrides, take_agent_oplog_over_at_epoch,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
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
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit_gc")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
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

    fn create_card_count(&self) -> usize {
        self.create_card_count.load(Ordering::SeqCst)
    }

    /// The invocation that derived or installed each concrete runtime card.
    fn runtime_card_invocations(&self) -> HashMap<CardId, InvocationId> {
        self.additional_cards
            .read()
            .expect("additional-card lock poisoned")
            .iter()
            .filter_map(|(card_id, card)| match card {
                StoredCard::Concrete(Card {
                    managed_by: Some(CardManagedBy::RuntimeDerived(provenance)),
                    ..
                }) => Some((*card_id, provenance.invocation_key)),
                _ => None,
            })
            .collect()
    }

    /// The number of distinct cards that the card service holds besides the root card.
    fn stored_card_count(&self) -> usize {
        self.additional_cards
            .read()
            .expect("additional-card lock poisoned")
            .len()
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
        // As the card service does, a card that is already revoked is reported as such.
        if self.authority.is_revoked_card(card_id) {
            return Ok(CardRevokeResult::AlreadyRevoked(format!(
                "permission card {card_id} is already revoked"
            )));
        }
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
            return Err(WorkerExecutorError::runtime(INJECTED_CARD_SERVICE_FAILURE));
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

/// The durable function that records the creation decision of an outbound RPC target.
const RPC_UPSERT: &str = "golem::rpc::wasm-rpc::upsert";

/// The durable function that records the creation decision of an outbound RPC agent without a
/// key.
const RPC_CREATE: &str = "golem::rpc::wasm-rpc::create";

/// The durable function of an awaited outbound RPC invocation.
const RPC_INVOKE_AND_AWAIT: &str = "golem::rpc::wasm-rpc::invoke_and_await";

/// The durable function of a scheduled outbound RPC invocation.
const RPC_SCHEDULE: &str = "golem::rpc::wasm-rpc::schedule";

/// The durable function that resolves the agent type of an outbound RPC target before it is
/// created or looked up.
const RPC_RESOLVE_AGENT_TYPE: &str = "golem::rpc::wasm-rpc::resolve-agent-type";

/// The durable function of a secret reveal, as the public oplog names it.
const SECRETS_REVEAL: &str = "golem::secrets::reveal::reveal";

/// The value of the string secret that the secret-handle and snapshot tests hold.
const SNAPSHOT_SECRET_VALUE: &str = "snapshot-secret-value";

/// The SHA-256 digest of [`SNAPSHOT_SECRET_VALUE`] that the guest returns after a reveal.
const SNAPSHOT_SECRET_DIGEST: &str =
    "c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490";

/// The failure that the scope-card service injects into a gated `check_cards` call.
const INJECTED_CARD_SERVICE_FAILURE: &str = "injected card service failure";

/// The durable function of a P3 TCP connect.
const P3_TCP_CONNECT: &str = "sockets::types::tcp-socket::connect";

/// How long a test waits for an agent to suspend on a promise.
const SUSPEND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a test waits for an agent to suspend on a promise when the suspension follows
/// long setup work, such as card derivations or a drain.
const LONG_SUSPEND_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a test waits for a step that a long replay or a guest gate precedes.
const LONG_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a test watches a listener after a replay to show that it did not connect.
const NO_CONNECTION_AFTER_REPLAY_WINDOW: Duration = Duration::from_millis(500);

/// How long a test watches a TCP listener or UDP socket to show that a denied operation did not
/// reach it.
const NO_CONNECTION_WINDOW: Duration = Duration::from_millis(200);

/// An executor whose card service answers from `authority`.
struct ScopeCardTest {
    context: TestContext,
    authority: Arc<ScopeCardAuthority>,
    executor: TestWorkerExecutor,
}

impl ScopeCardTest {
    /// Starts an executor with the scope-card service and agent sockets.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
    ) -> anyhow::Result<Self> {
        Self::start_with(deps, TestContext::new(last_unique_id), |overrides| {
            overrides.with_agent_sockets()
        })
        .await
    }

    /// Starts an executor with the scope-card service, without agent sockets, and with the
    /// overrides that `extend` adds.
    async fn start_with(
        deps: &WorkerExecutorTestDependencies,
        context: TestContext,
        extend: impl FnOnce(TestExecutorOverrides) -> TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let authority = Arc::new(ScopeCardAuthority::default());
        let executor =
            start_with_overrides(deps, &context, extend(scope_card_overrides(&authority))).await?;
        Ok(Self {
            context,
            authority,
            executor,
        })
    }
}

pub(crate) fn scope_card_overrides(authority: &Arc<ScopeCardAuthority>) -> TestExecutorOverrides {
    let authority = authority.clone();
    TestExecutorOverrides {
        create_card_service: Some(Arc::new(move || {
            Arc::new(ScopeCardService {
                authority: authority.clone(),
            })
        })),
        ..Default::default()
    }
}

/// Makes the initial card of `agent_id`'s type the authority's root card. The authority answers
/// `check_cards` for its last root card only.
pub(crate) fn configure_scope_card_root(
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<CardId> {
    let card = initial_card(component, &agent_id.agent_type.0)?;
    let card_id = card.card_id();
    authority.set_root_card(card);
    Ok(card_id)
}

/// Makes the agent's initial card the root card, then starts the agent.
async fn start_card_agent(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<(CardId, OwnedAgentId)> {
    let root_card_id = configure_scope_card_root(authority, component, agent_id)?;
    let worker = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    Ok((root_card_id, worker))
}

/// An invocation started with a fixed idempotency key that waits on a release promise.
struct HeldInvocation {
    key: IdempotencyKey,
    method: &'static str,
    params: TypedSchemaValue,
    release: PromiseId,
}

/// Creates a release promise on `promise_owner` and starts `method` on `caller` with the
/// parameters that `params` builds from it. The invocation stays pending until
/// [`HeldInvocation::release_and_await`].
async fn hold_invocation(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    promise_owner: &ParsedAgentKey,
    caller: &ParsedAgentKey,
    method: &'static str,
    params: impl FnOnce(PromiseId) -> TypedSchemaValue,
) -> anyhow::Result<HeldInvocation> {
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
            component,
            promise_owner,
            "create_release_promise",
            data_value!(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let params = params(release.clone());
    executor
        .invoke_agent_with_key(component, caller, &key, method, params.clone())
        .await?;
    Ok(HeldInvocation {
        key,
        method,
        params,
        release,
    })
}

impl HeldInvocation {
    /// Completes the release promise and awaits the invocation by its idempotency key.
    async fn release_and_await<T: FromSchema + Send>(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        caller: &ParsedAgentKey,
    ) -> anyhow::Result<T> {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &self.release,
                vec![1],
            )
            .await?;
        executor
            .invoke_and_await_typed_with_key(
                component,
                caller,
                &self.key,
                self.method,
                self.params.clone(),
            )
            .await
    }
}

/// Revokes the authority's cards and queues the revocation of `root_card_id` on `worker`.
async fn revoke_and_queue(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    worker: &OwnedAgentId,
    root_card_id: CardId,
) -> anyhow::Result<()> {
    authority.revoke();
    executor
        .queue_card_revocation(&worker.agent_id, root_card_id)
        .await?;
    Ok(())
}

/// The index of the first `CardRevokedCascade` entry that names `card_id`.
fn cascade_index(oplog: &[PublicOplogEntryWithIndex], card_id: CardId) -> Option<OplogIndex> {
    oplog
        .iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::CardRevokedCascade(params)
                    if params.revoked_card_ids.contains(&card_id)
            )
        })
        .map(|entry| entry.oplog_index)
}

/// A concrete card that grants the card verb `verb` on every card.
fn concrete_card(
    parent_ids: Vec<CardId>,
    verb: &str,
    expires_at: Option<jiff::Timestamp>,
) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids,
        lower_positive: vec![
            parse_permission_fields("card", "*", "*", verb, "*").expect("valid card grant"),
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

/// A string agent secret at the path `secretPath`.
fn string_secret(environment_id: EnvironmentId, value: &str) -> AgentSecret {
    AgentSecret {
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        id: AgentSecretId::new(),
        environment_id,
        path: CanonicalAgentSecretPath(vec!["secretPath".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(value.to_string())),
    }
}

/// Agent config entries with string values.
fn config_entries(entries: &[(&str, &str)]) -> Vec<AgentConfigEntryDto> {
    entries
        .iter()
        .map(|(key, value)| AgentConfigEntryDto {
            path: vec![key.to_string()],
            value: serde_json::Value::String(value.to_string()).into(),
        })
        .collect()
}

/// Asserts that a guest call returned an error that `matches` accepts.
#[track_caller]
fn assert_guest_error<T: std::fmt::Debug>(
    result: &Result<T, String>,
    matches: impl Fn(&str) -> bool,
    what: &str,
) {
    assert!(
        result.as_ref().is_err_and(|error| matches(error)),
        "{what}: {result:?}"
    );
}

/// The `agent-error` variant of an `RpcError::RemoteAgentError` that a guest returns.
#[derive(Clone, Copy, Debug)]
enum RemoteAgentErrorKind {
    InvalidType,
    InvalidInput,
}

/// Asserts that `result` is the `Debug` rendering of `RpcError::RemoteAgentError` with the
/// `agent-error` variant `kind`, which the host API test guest returns as its error.
#[track_caller]
fn assert_remote_agent_error<T: std::fmt::Debug>(
    result: &Result<T, String>,
    kind: RemoteAgentErrorKind,
    what: &str,
) {
    let variant = format!("RpcError::RemoteAgentError(AgentError::{kind:?}(");
    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.starts_with(&variant) && error.ends_with("))")),
        "{what} must return {variant}..)): {result:?}"
    );
}

fn access_denied(error: &str) -> bool {
    error.contains("AccessDenied")
}

fn denied(error: &str) -> bool {
    error.contains("Denied")
}

/// Keeps only the self view of the agent permissions in an agent type's initial card.
fn only_self_view(config: &mut AgentTypeProvisionConfigCreation) {
    let positive = &mut config.initial_permissions.lower_bound.positive;
    positive.retain(|permission| !matches!(permission, PolymorphicPermissionPattern::Agent(_)));
    positive.push(
        parse_polymorphic_permission("agent(?agent) @ * : view : *")
            .expect("valid self-view permission"),
    );
}

/// Parses grant patterns that are constants of a test.
fn parse_grants(grants: &[&str]) -> Vec<PolymorphicPermissionPattern> {
    grants
        .iter()
        .map(|grant| parse_polymorphic_permission(grant).expect("valid test grant"))
        .collect()
}

/// Asserts that nothing connects to `listener` within `window`.
async fn assert_no_connection(listener: &TcpListener, window: Duration, what: &str) {
    assert!(
        tokio::time::timeout(window, listener.accept())
            .await
            .is_err(),
        "{what}"
    );
}

/// Runs `invocation` while the End of its next `function` call is held, calls `while_held`,
/// then lets the End fail, so a retry has to repair the call from its Start alone.
async fn invoke_losing_end<F: Future>(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
    function: HostFunctionName,
    invocation: F,
    while_held: impl FnOnce(),
) -> F::Output {
    let (entered, release) = executor.gate_next_oplog_function_end(agent_id, function, true);
    let lose_end = async {
        entered.await.expect("the call must reach its End");
        while_held();
        release.send(()).expect("the End must still be waiting");
    };
    let (result, ()) = tokio::join!(invocation, lose_end);
    result
}

async fn assert_scope_absent(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &ParsedAgentKey,
    scope_card_id: SchemaCardId,
) -> anyhow::Result<()> {
    let present = executor
        .invoke_and_await_typed::<bool>(component, target, "has_card", data_value!(scope_card_id))
        .await?;
    assert!(!present, "scope card must not survive invocation end");
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn scope_cards_are_delivered_by_awaited_rpc_and_removed_at_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "await-caller");
    let target_name = "await-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let (present, parent_matches, inspect_matches, scope_card_id) = executor
        .invoke_and_await_typed::<(bool, bool, bool, SchemaCardId)>(
            &component,
            &caller,
            "invoke_and_await_scope",
            data_value!(target_name),
        )
        .await?;
    assert_eq!(
        (present, parent_matches, inspect_matches),
        (true, true, true)
    );
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;

    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn rpc_upsert_keeps_its_lent_scope_when_the_prelude_outlives_export_return(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        overrides.with_component_service_outage(&outage)
    })
    .await?;
    // Only the lent scope lets the borrower create agents: its own initial card has no `agent`
    // grant, and the lender's initial card can derive the scope card.
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Agent(_)));
        })
        .grant("GolemHostApi", scope_card_initial_permissions())
        .store()
        .await?;
    authority.add_card(initial_card(&component, "ScopeCardAgent")?);
    let lender = agent_key!("GolemHostApi", "upsert-scope-lender");
    let (_, lender_worker) = start_card_agent(&executor, &authority, &component, &lender).await?;
    let borrower_name = "upsert-scope-borrower";
    let borrower = agent_key!("ScopeCardAgent", borrower_name);
    let borrower_worker = executor
        .start_agent(&component.id, borrower.clone())
        .await?;
    let mut promises = Vec::new();
    for _ in 0..4 {
        promises.push(
            executor
                .invoke_and_await_typed::<PromiseId>(
                    &component,
                    &borrower,
                    "create_release_promise",
                    data_value!(),
                )
                .await?,
        );
    }
    let [begin, discard, ready, never]: [PromiseId; 4] = promises.try_into().unwrap();
    let witness_name = "upsert-scope-witness";
    let witness = executor.keyed_agent_id(
        component.environment_id,
        &agent_key!("GolemHostApi", witness_name),
    )?;

    let mut output = executor
        .make_worker_log_event_stream(&borrower_worker)
        .await?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(
        borrower_name,
        witness_name,
        begin.clone(),
        discard.clone(),
        format!("{TEST_ENVIRONMENT_OWNER}/*/*")
    );
    let request = executor
        .invocation(&component, "lend_rpc_scope_for_upsert")
        .on_agent(&lender_worker)
        .with_component_id()
        .input(params.clone())?
        .idempotency_key(&key)
        .with_request_key()
        .mode(AgentInvocationMode::Schedule)
        .build()?;
    executor.invoke_agent_session(request).await?;
    output
        .wait_for_stdout("waiting to begin scoped upsert\n", GATE_TIMEOUT)
        .await?;
    let gate = outage.gate_cached_metadata();
    executor
        .complete_promise(&component.environment_id, &begin, vec![])
        .await?;
    within(GATE_TIMEOUT, "scoped upsert prelude", gate.entered).await??;
    executor.commit_oplog(&borrower_worker.agent_id).await?;
    let prefix = executor
        .get_oplog(&borrower_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        prefix.starts_of(RPC_UPSERT).is_empty(),
        "the held prelude precedes connection admission"
    );
    let prelude = prefix
        .starts_of(RPC_RESOLVE_AGENT_TYPE)
        .last()
        .unwrap()
        .oplog_index;
    let original_invocation = prefix
        .method_starts("upsert_before_return")
        .last()
        .unwrap()
        .oplog_index;
    executor
        .complete_promise(&component.environment_id, &discard, vec![])
        .await?;
    let result = within(
        GATE_TIMEOUT,
        "scoped export returns before preparation completes",
        executor.invoke_and_await_agent_by_id(
            &component,
            &lender_worker,
            Some(&key),
            "lend_rpc_scope_for_upsert",
            params,
        ),
    )
    .await??
    .into_typed::<Option<Result<(), String>>>()?;
    assert_eq!(result, None);
    executor.commit_oplog(&borrower_worker.agent_id).await?;
    let returned = executor
        .get_oplog(&borrower_worker, OplogIndex::INITIAL)
        .await?;
    assert!(returned.call(prelude).ends.is_empty());
    assert!(returned.starts_of(RPC_UPSERT).is_empty());
    let _ = gate.release.send(());
    executor
        .wait_for_status(&borrower_worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    assert!(
        executor.get_worker_metadata_opt(&witness).await?.is_some(),
        "the retained pre-return upsert must create its target under the lent scope"
    );
    let history = executor
        .get_oplog(&borrower_worker, OplogIndex::INITIAL)
        .await?;
    let starts = history.starts_of(RPC_UPSERT);
    assert_eq!(starts.len(), 1);
    let start = starts[0];
    let PublicOplogEntry::Start(entry) = &start.entry else {
        unreachable!()
    };
    assert_eq!(
        entry.invocation_id.as_ref().map(|id| id.anchor),
        Some(original_invocation)
    );
    let call = history.call(start.oplog_index);
    assert!(
        call.end_response::<HostResponseGolemRpcCreate>()?
            .result
            .is_ok()
    );
    assert_eq!(call.ends.len(), 1);
    assert_eq!(call.discards.len(), 1);
    assert!(call.deliveries.is_empty());
    assert!(call.cancellations.is_empty());

    // Without the lent scope the borrower may not create agents.
    executor
        .complete_promise(&component.environment_id, &ready, vec![])
        .await?;
    let control_name = "upsert-scope-control-witness";
    let control = executor.keyed_agent_id(
        component.environment_id,
        &agent_key!("GolemHostApi", control_name),
    )?;
    let denial = executor
        .invoke_and_await_typed::<Option<Result<(), String>>>(
            &component,
            &borrower,
            "upsert_before_return",
            data_value!(control_name, ready, never),
        )
        .await?
        .expect("the control has no completed discard signal");
    assert_guest_error(
        &denial,
        denied,
        "without the lent scope upsert must be denied",
    );
    assert!(executor.get_worker_metadata_opt(&control).await?.is_none());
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "return-cut-off-caller");
    let target_name = "return-cut-off-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let before_return = executor
        .invoke_and_await_typed::<Option<SchemaCardId>>(
            &component,
            &caller,
            "lend_scope_around_return",
            data_value!(target_name),
        )
        .await?;
    assert!(
        before_return.is_some(),
        "a call made before the export returned must list the lent scope card"
    );
    let after_return = executor
        .invoke_and_await_typed::<Vec<Option<SchemaCardId>>>(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?;
    assert_eq!(
        after_return,
        vec![None],
        "background work after the export returned must not list the lent scope card"
    );

    let executor = executor.restart(Teardown::Drop).await?;

    let replayed = executor
        .invoke_and_await_typed::<Vec<Option<SchemaCardId>>>(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?;
    assert_eq!(
        replayed,
        vec![None],
        "replay reproduces the recorded cut-off"
    );

    let before_return = executor
        .invoke_and_await_typed::<Option<SchemaCardId>>(
            &component,
            &caller,
            "lend_scope_around_return",
            data_value!(target_name),
        )
        .await?;
    assert!(
        before_return.is_some(),
        "after the restart, a call made before the export returned must list the lent scope card"
    );
    let after_return = executor
        .invoke_and_await_typed::<Vec<Option<SchemaCardId>>>(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "handle-cut-off-caller");
    let target_name = "handle-cut-off-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let witness_name = "handle-cut-off-witness";
    start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;

    let lend = async |executor: &TestWorkerExecutor| -> anyhow::Result<Vec<(String, bool)>> {
        executor
            .invoke_and_await_typed::<Vec<(String, bool)>>(
                &component,
                &caller,
                "lend_scope_for_handle_use",
                data_value!(target_name, witness_name),
            )
            .await
    };
    let checks_after_return =
        async |executor: &TestWorkerExecutor| -> anyhow::Result<Vec<Vec<(String, bool)>>> {
            executor
                .invoke_and_await_typed::<Vec<Vec<(String, bool)>>>(
                    &component,
                    &target,
                    "lent_scope_handle_checks_after_return",
                    data_value!(),
                )
                .await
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

    let executor = executor.restart(Teardown::Drop).await?;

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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
/// before the root expires. The background work then stays resident in an awaited call until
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "drain-roots-caller");
    let target_name = "drain-roots-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let witness_name = "drain-roots-witness";
    let witness = agent_key!("ScopeCardAgent", witness_name);
    let (root_card, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let witness_worker = executor.start_agent(&component.id, witness.clone()).await?;

    // Whole seconds, so the expiry survives any timestamp encoding unchanged.
    let now = jiff::Timestamp::from_second(jiff::Timestamp::now().as_second())
        .expect("the current time is a valid timestamp");
    let root_expiry = now + jiff::SignedDuration::from_secs(40);
    let expiring_root = concrete_card(vec![root_card], "inspect", Some(root_expiry));
    let expiring_root_id = expiring_root.card_id();
    authority.add_card(expiring_root.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, expiring_root)
        .await?;

    let witness_release = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &witness,
            "create_release_promise",
            data_value!(),
        )
        .await?;
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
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
        .await?;
    executor
        .wait_for_status(&target_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    // The witness suspends only after the callee's replay finished and its
    // background work called `await_release`.
    executor
        .wait_for_status(
            &witness_worker,
            AgentStatus::Suspended,
            LONG_SUSPEND_TIMEOUT,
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
    let after_return = executor
        .invoke_and_await_typed::<Vec<Option<SchemaCardId>>>(
            &component,
            &target,
            "lent_scope_observations_after_return",
            data_value!(),
        )
        .await?;
    assert_eq!(
        after_return,
        vec![None],
        "a crash after the final outcome must not give the lent scope card back to the \
         background work"
    );

    let target_oplog = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        cascade_index(&target_oplog, expiring_root_id).is_some(),
        "the callee must revoke the expired root of the hidden scope card"
    );
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// Waits until the first invocation of `method` on `worker` settled, and returns its ID.
async fn await_method_settled(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<InvocationId> {
    poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(50),
        format!("the settlement of {method}"),
        async || {
            let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
            let invocation =
                oplog
                    .method_starts(method)
                    .first()
                    .and_then(|start| match &start.entry {
                        PublicOplogEntry::AgentInvocationStarted(started) => {
                            match &started.invocation {
                                PublicAgentInvocation::AgentMethodInvocation(call) => {
                                    Some(call.invocation_id)
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    });
            let settled = invocation.filter(|invocation| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(settled)
                        if settled.invocation_id == *invocation)
                })
            });
            Ok(settled.ok_or_else(|| "not settled".to_string()))
        },
    )
    .await
}

/// Alice's invocation of an agent that is not serial leaves a task that waits on in-guest state,
/// and settles. Bob's invocation gets a lent scope card, wakes the task and keeps running. The task
/// still belongs to Alice's invocation (1.2 Rules 8 and 18), whose cards ended with it (5.3 Rule
/// 28), so it has the agent's own authority: it neither sees nor uses Bob's card, also not through
/// Bob's handle in the shared agent value. Bob uses the card before and after.
///
/// The same task decides afresh after Bob's invocation settled, and again after a real restart. A
/// card installed in the agent's own wallet after Alice's invocation settled authorizes it. A last
/// restart replays every decision.
#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn a_task_of_a_settled_invocation_never_uses_a_card_lent_to_the_invocation_that_wakes_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let lent_env = ("LENT_ENV".to_string(), "lent".to_string());
    let own_env = ("OWN_ENV".to_string(), "own".to_string());
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("SharedScopeAgent")
        .with_env("SharedScopeAgent", vec![lent_env.clone(), own_env])
        .with_env("ScopeCardAgent", vec![lent_env])
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&["env(?env/*/*) @ * : read : LENT_ENV"]),
        )
        .grant("SharedScopeAgent", scope_card_initial_permissions())
        .grant(
            "SharedScopeAgent",
            parse_grants(&["agent(?env/*/*) @ * : * : *"]),
        )
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "late-task-caller");
    let witness_name = "late-task-witness";
    let witness = agent_key!("ScopeCardAgent", witness_name);
    let target_name = "late-task-target";
    let target = agent_key!("SharedScopeAgent", target_name);
    start_card_agent(&executor, &authority, &component, &caller).await?;
    executor.start_agent(&component.id, witness).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let create_release = async || {
        executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &target,
                "create_release",
                data_value!(),
            )
            .await
    };
    let after_bob = create_release().await?;
    let after_restart = create_release().await?;

    executor
        .invoke_and_await_agent(
            &component,
            &target,
            "leave_scope_user",
            data_value!(witness_name, vec![after_bob.clone(), after_restart.clone()]),
        )
        .await?;
    await_method_settled(&executor, &target_worker, "leave_scope_user").await?;
    let (waker_checks, task_checks) = executor
        .invoke_and_await_typed::<(Vec<(String, bool)>, Vec<(String, bool)>)>(
            &component,
            &caller,
            "lend_env_scope_to_waker",
            data_value!(target_name, witness_name, TEST_ENVIRONMENT_OWNER),
        )
        .await?;

    let named = |checks: &[&str]| {
        checks
            .iter()
            .map(|check| (check.to_string(), true))
            .collect::<Vec<_>>()
    };
    let isolated = |own_grant: bool| {
        let mut checks = named(&[
            "the wallet lists no lent card",
            "the lent grant does not authorize",
            "lending the held card is denied",
            "deriving from the held card is not permitted",
        ]);
        checks.push(("the agent's own grant authorizes".to_string(), own_grant));
        checks
    };
    assert_eq!(
        waker_checks,
        named(&[
            "the wallet lists the lent card",
            "the lent grant authorizes",
            "lending the lent card is permitted",
        ]),
        "Bob's own invocation uses its card"
    );
    assert_eq!(task_checks, isolated(false), "Alice's task used Bob's card");

    await_method_settled(&executor, &target_worker, "wake_scope_user").await?;
    let own_card = own_env_card();
    authority.add_card(own_card.clone());
    executor
        .queue_card_install(&target_worker.agent_id, own_card)
        .await?;
    executor
        .complete_promise(&context.default_environment_id, &after_bob, vec![1])
        .await?;
    await_scope_user_rounds(&executor, &target_worker, 2).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let rounds = vec![isolated(false), isolated(true), isolated(true)];
    let replayed_checks = scope_user_checks(&executor, &component, &target).await?;
    assert_eq!(
        replayed_checks,
        rounds[..2],
        "beside Bob's invocation, and after it settled"
    );
    await_method_settled(&executor, &target_worker, "scope_user_checks").await?;
    executor
        .complete_promise(&context.default_environment_id, &after_restart, vec![1])
        .await?;
    await_scope_user_rounds(&executor, &target_worker, 3).await?;
    let live_checks = scope_user_checks(&executor, &component, &target).await?;
    assert_eq!(
        live_checks, rounds,
        "the task decides afresh after a restart"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed_checks = scope_user_checks(&executor, &component, &target).await?;
    assert_eq!(replayed_checks, rounds, "the replay decides the same");
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

/// A card that lets the agents of the test environment read `OWN_ENV`.
fn own_env_card() -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields(
                "env",
                &format!("{TEST_ENVIRONMENT_OWNER}/*/*"),
                "*",
                "read",
                "OWN_ENV",
            )
            .expect("valid env grant"),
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

/// Waits until the task of `leave_scope_user` made `rounds` rounds of checks. It reads the oplog, so
/// no other invocation runs on the agent meanwhile.
async fn await_scope_user_rounds(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    rounds: usize,
) -> anyhow::Result<()> {
    poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(50),
        format!("round {rounds} of the task's checks"),
        async || {
            // No invocation commits the entries of the idle agent's work.
            executor.commit_oplog(&worker.agent_id).await?;
            let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
            let made = oplog.count_of(|entry| {
                matches!(entry, PublicOplogEntry::Log(log) if log.message == "scope user checked\n")
            });
            Ok(if made == rounds {
                Ok(())
            } else {
                Err(format!("{made} rounds"))
            })
        },
    )
    .await
}

async fn scope_user_checks(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &ParsedAgentKey,
) -> anyhow::Result<Vec<Vec<(String, bool)>>> {
    executor
        .invoke_and_await_typed(component, target, "scope_user_checks", data_value!())
        .await
}

/// A task of Alice's settled invocation derives a card and installs another in a second agent,
/// while Bob's invocation, which woke it, runs. Both cards name Alice's invocation, which the task
/// belongs to (1.2 Rules 8 and 18), and Bob's own card names Bob's. A real restart replays the
/// same cards and creates none.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_task_of_a_settled_invocation_derives_and_installs_cards_under_its_own_invocation(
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
        .grant("SharedScopeAgent", scope_card_initial_permissions())
        .grant(
            "SharedScopeAgent",
            parse_grants(&[
                "card(*) @ * : install : *",
                "env(*/*/*/*/*) @ * : read : LENT_ENV",
            ]),
        )
        .store()
        .await?;
    let deriver = agent_key!("SharedScopeAgent", "late-deriver");
    let recipient = agent_key!("ScopeCardAgent", "late-install-recipient");
    let (_, deriver_worker) = start_card_agent(&executor, &authority, &component, &deriver).await?;
    let recipient_worker = executor.start_agent(&component.id, recipient).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &deriver,
            "leave_card_deriver",
            data_value!(recipient_worker.agent_id),
        )
        .await?;
    let alice = await_method_settled(&executor, &deriver_worker, "leave_card_deriver").await?;
    let (late_card, bobs_card) = executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &deriver,
            "wake_card_deriver",
            data_value!(),
        )
        .await?;
    let bob = await_method_settled(&executor, &deriver_worker, "wake_card_deriver").await?;

    let mut invocations = authority.runtime_card_invocations();
    assert_eq!(invocations.remove(&CardId(late_card.uuid)), Some(alice));
    assert_eq!(invocations.remove(&CardId(bobs_card.uuid)), Some(bob));
    assert_eq!(
        invocations.into_values().collect::<Vec<_>>(),
        vec![alice],
        "the one other card is the child that the task installed"
    );

    let created = authority.create_card_count();
    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_typed::<Option<SchemaCardId>>(
            &component,
            &deriver,
            "late_derived_card",
            data_value!(),
        )
        .await?;
    assert_eq!(replayed, Some(late_card));
    assert_eq!(
        authority.create_card_count(),
        created,
        "the replay creates no card"
    );
    executor.check_oplog_is_queryable(&deriver_worker).await?;
    Ok(())
}

/// A task of Alice's settled invocation derives a scope card and tries to lend it, while Bob's
/// invocation, which woke it, runs. A scope card is valid only during the invocation that derived
/// it, and the task's invocation ended, so the lend is denied, also while Bob's invocation may
/// lend a card that it derives. A real restart replays the denial.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_task_of_a_settled_invocation_cannot_lend_as_the_invocation_that_wakes_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("SharedScopeAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let lender = agent_key!("SharedScopeAgent", "late-lender");
    let witness_name = "late-lend-witness";
    let (_, lender_worker) = start_card_agent(&executor, &authority, &component, &lender).await?;
    executor
        .start_agent(&component.id, agent_key!("ScopeCardAgent", witness_name))
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &lender,
            "leave_scope_lender",
            data_value!(witness_name),
        )
        .await?;
    await_method_settled(&executor, &lender_worker, "leave_scope_lender").await?;
    let (late, own) = executor
        .invoke_and_await_typed::<(bool, bool)>(
            &component,
            &lender,
            "wake_scope_lender",
            data_value!(witness_name),
        )
        .await?;
    assert!(own, "Bob's invocation lends the card that it derived");
    assert!(!late, "Alice's task lent a card as Bob's invocation");

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_typed::<Option<bool>>(
            &component,
            &lender,
            "late_lend_permitted",
            data_value!(),
        )
        .await?;
    assert_eq!(replayed, Some(false));
    executor.check_oplog_is_queryable(&lender_worker).await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let lent_env = vec![("LENT_ENV".to_string(), "lent".to_string())];
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("SealedScopeAgent")
        .with_env("SealedScopeAgent", lent_env.clone())
        .with_env("ScopeCardAgent", lent_env)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&["env(?env/*/*) @ * : read : LENT_ENV"]),
        )
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "lent-env-caller");
    let sealed_target_name = "sealed-target";
    let sealed_target = agent_key!("SealedScopeAgent", sealed_target_name);
    let inspecting_target_name = "inspecting-target";
    let inspecting_target = agent_key!("ScopeCardAgent", inspecting_target_name);
    start_card_agent(&executor, &authority, &component, &caller).await?;
    let sealed_worker = executor
        .start_agent(&component.id, sealed_target.clone())
        .await?;

    // Without card:inspect the lent scope card stays out of the wallet listing,
    // but its grant still lets the callee read the variable during the call.
    let (listed, value, slot_grant_is_invalid, root_card_id) = executor
        .invoke_and_await_typed::<(Option<SchemaCardId>, Option<String>, bool, SchemaCardId)>(
            &component,
            &caller,
            "lend_env_scope",
            data_value!(sealed_target_name, true, TEST_ENVIRONMENT_OWNER),
        )
        .await?;
    assert!(listed.is_none(), "a sealed scope card must not be listed");
    assert_eq!(value.as_deref(), Some("lent"));
    assert!(
        slot_grant_is_invalid,
        "a requested grant with an owner slot must be an invalid pattern"
    );

    // The callee itself has no grant for the variable.
    let (listed, value) = executor
        .invoke_and_await_typed::<(Option<SchemaCardId>, Option<String>)>(
            &component,
            &sealed_target,
            "lent_scope_observation",
            data_value!(root_card_id),
        )
        .await?;
    assert_eq!((listed, value), (None, None));

    let (listed, _, _, _) = executor
        .invoke_and_await_typed::<(Option<SchemaCardId>, Option<String>, bool, SchemaCardId)>(
            &component,
            &caller,
            "lend_env_scope",
            data_value!(inspecting_target_name, false, TEST_ENVIRONMENT_OWNER),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "revoked-lent-caller");
    let target_name = "revoked-lent-target";
    let target = agent_key!("SealedScopeAgent", target_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    // The callee may inspect cards through its own card, which the revocation
    // of the scope card's root does not touch.
    let target_card = initial_card(&component, &target.agent_type.0)?;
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
        .invoke_and_await_typed_with_key::<(bool, bool)>(
            &component,
            &caller,
            &key,
            "lend_scope_to_observer",
            params,
        )
        .await?;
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
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", agent_name);
    let (root_card_id, worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
    let extra = registry_test_card();
    let extra_id = extra.card_id();
    authority.add_card(extra.clone());
    executor.queue_card_install(&worker.agent_id, extra).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &caller, "wallet_card_count", data_value!())
            .await?,
        2
    );

    let unchanged = executor
        .invoke_and_await_typed::<Vec<u64>>(&component, &caller, read.method(), data_value!(reads))
        .await?;
    assert_eq!(unchanged.len(), reads as usize);
    assert!(
        unchanged.iter().all(|observed| *observed == unchanged[0]),
        "reads of an unchanged wallet must agree: {unchanged:?}"
    );
    if matches!(read, WalletRead::CardCount) {
        assert_eq!(unchanged[0], 2);
    }
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Vec<u64>>(
                &component,
                &caller,
                "remembered_wallet_observations",
                data_value!()
            )
            .await?,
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
    let executor = executor.restart(Teardown::Drop).await?;
    let reconstructed = executor
        .invoke_and_await_typed::<Vec<u64>>(
            &component,
            &caller,
            "remembered_wallet_observations",
            data_value!(),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
    let (root_card_id, worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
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
        within(
            LONG_WAIT_TIMEOUT,
            "the gap marker append gate",
            gap.entered(),
        )
        .await?;
        match decision.installed_card_verb() {
            None => {
                owner
                    .primary()
                    .queue_card_revocations(&[root_card_id])
                    .await?;
            }
            Some(verb) => {
                let card = concrete_card(vec![root_card_id], verb, None);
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
    let executor = executor.restart(Teardown::Drop).await?;
    let reconstructed = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &caller,
            "remembered_card_decisions",
            data_value!(),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "labelled-wallet-caller");
    let target_name = "labelled-wallet-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let root_card = configure_scope_card_root(&authority, &component, &caller)?;
    let root_card_id = SchemaCardId::from(root_card.0);
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, target.clone()).await?;

    let concrete_card = concrete_card(vec![root_card], "inspect", None);
    let concrete_card_id = SchemaCardId::from(concrete_card.card_id().0);
    authority.add_card(concrete_card.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, concrete_card)
        .await?;

    // The initial card is a template card; the installed card is concrete.
    let wallet = executor
        .invoke_and_await_typed::<LabelledWallet>(
            &component,
            &caller,
            "labelled_wallet",
            data_value!(),
        )
        .await?;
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
        .invoke_and_await_typed::<LabelledWallet>(
            &component,
            &caller,
            "lend_scope_to_wallet_lister",
            data_value!(target_name),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "expiring-scope-caller");
    let target_name = "expiring-scope-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let (root_card, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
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
        let card = concrete_card(vec![root_card], "inspect", Some(expires_at));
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
        .invoke_and_await_typed::<(
            Option<(i64, u32)>,
            Option<(i64, u32)>,
            (bool, Option<(i64, u32)>),
        )>(
            &component,
            &caller,
            "expiring_scope_expiries",
            data_value!(target_name, parent_expiries),
        )
        .await?;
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
async fn scope_cards_reject_persistent_arguments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "rejection-caller");
    start_card_agent(&executor, &authority, &component, &caller).await?;

    let persistent_denied = executor
        .invoke_and_await_typed::<bool>(
            &component,
            &caller,
            "persistent_scope_is_denied",
            data_value!("rejection-target"),
        )
        .await?;
    assert!(
        persistent_denied,
        "a persistent card must not be accepted as the scope-card argument"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let wallet_cards = executor
        .invoke_and_await_typed::<u32>(&component, &caller, "wallet_card_count", data_value!())
        .await?;
    assert!(
        wallet_cards > 0,
        "the caller must recover by replaying the recorded scope-card denial"
    );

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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "revocation-caller");
    let target_name = "revocation-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let root_card_id = configure_scope_card_root(&authority, &component, &caller)?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &target,
        &caller,
        "invoke_scope_after_promise",
        |release| data_value!(target_name, release),
    )
    .await?;
    executor
        .wait_for_status(&target_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    authority.revoke();

    let (before, after, scope_card_id) = held
        .release_and_await::<(bool, bool, SchemaCardId)>(&executor, &component, &caller)
        .await?;
    assert_eq!((before, after), (true, false));
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;

    let target_oplog = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        cascade_index(&target_oplog, root_card_id).is_some(),
        "the target must apply the revocation of the scope card's root"
    );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "replay-caller");
    let target_name = "replay-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &target,
        &caller,
        "invoke_scope_after_promise",
        |release| data_value!(target_name, release),
    )
    .await?;
    executor
        .wait_for_status(&target_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    let caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let creation_start = caller_oplog
        .starts_of(RPC_UPSERT)
        .first()
        .expect("the first admitted RPC call must durably record target creation")
        .oplog_index;
    let creation_response = caller_oplog
        .call(creation_start)
        .end_response::<HostResponseGolemRpcCreate>()
        .expect("the creation decision must complete before RPC dispatch");
    let persisted_fingerprint = creation_response
        .result
        .expect("the admitted creation must persist its target fingerprint");
    assert!(!persisted_fingerprint.0.is_nil());
    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .wait_for_status(&target_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    let (before, after, scope_card_id) = held
        .release_and_await::<(bool, bool, SchemaCardId)>(&executor, &component, &caller)
        .await?;
    assert_eq!((before, after), (true, true));
    assert_scope_absent(&executor, &component, &target, scope_card_id).await?;
    let replayed_caller_oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let invocation_start = replayed_caller_oplog
        .starts_of(RPC_INVOKE_AND_AWAIT)
        .first()
        .expect("the admitted RPC call must have a durable invocation Start")
        .oplog_index;
    assert!(
        creation_start < invocation_start,
        "target creation must be durable before the invocation Start"
    );
    assert_eq!(
        replayed_caller_oplog.starts_of(RPC_UPSERT).len(),
        1,
        "restart must replay the recorded creation and validate its fingerprint without appending a duplicate"
    );
    executor.check_oplog_is_queryable(&caller_worker).await?;
    executor.check_oplog_is_queryable(&target_worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn outbound_rpc_create_requires_whole_agent_authority_for_the_concrete_child_with_a_wildcard_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    outbound_rpc_create_for_a_concrete_child_invoke_grant(last_unique_id, deps, host_api_tests, "*")
        .await
}

#[test]
#[timeout("2m")]
async fn outbound_rpc_create_requires_whole_agent_authority_for_the_concrete_child_with_a_method_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    outbound_rpc_create_for_a_concrete_child_invoke_grant(
        last_unique_id,
        deps,
        host_api_tests,
        "get_self_uri",
    )
    .await
}

/// Calls an allowed and another child over RPC from a caller whose card grants invocation of the
/// allowed child for `resource` only. Only a whole-agent grant lets the RPC create the child.
async fn outbound_rpc_create_for_a_concrete_child_invoke_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: &str,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let allowed_child = crate::agent::keyed_agent_id(
        context.default_environment_id,
        &agent_key!("GolemHostApi", "allowed-child"),
    );
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .grant(
            "GolemHostApi",
            [parse_polymorphic_permission(&format!(
                "agent(?component/{}) @ * : invoke : {resource}",
                allowed_child.agent_id
            ))
            .expect("valid concrete-child invocation permission")],
        )
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "concrete-create-caller");
    start_card_agent(&executor, &authority, &component, &caller).await?;
    for name in ["allowed-child", "other-child"] {
        let child = crate::agent::keyed_agent_id(
            component.environment_id,
            &agent_key!("GolemHostApi", name),
        );
        let result = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &caller,
                "outbound_agent_rpc_invoke_and_await_result",
                data_value!("GolemHostApi", name, "get_self_uri"),
            )
            .await?;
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
            assert_guest_error(
                &result,
                denied,
                &format!("resource={resource}, child={name}"),
            );
            assert!(executor.get_worker_metadata_opt(&child).await?.is_none());
        }
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let type_grant = type_grant
        .map(|grant| parse_polymorphic_permission(grant).expect("valid type invoke grant"));
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .grant("GolemHostApi", type_grant)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "type-grant-rpc-caller");
    start_card_agent(&executor, &authority, &component, &caller).await?;
    let unkeyed_target = executor
        .create_unkeyed_agent(
            &component.id,
            None,
            agent_key!("GolemHostApi", "type-grant-rpc-target"),
            HashMap::new(),
        )
        .await?;

    let unkeyed = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &caller,
            "outbound_agent_rpc_invoke_by_id_and_await_result",
            data_value!("GolemHostApi", unkeyed_target.agent_id.0, "get_self_uri"),
        )
        .await?;
    let keyed = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &caller,
            "outbound_agent_rpc_invoke_and_await_result",
            data_value!("GolemHostApi", "type-grant-rpc-target", "get_self_uri"),
        )
        .await?;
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
    assert_guest_rpc_denial(
        &unkeyed,
        "RPC by ID to an unkeyed agent without an invoke grant",
    );
    assert_guest_rpc_denial(&keyed, "RPC by key to a new agent without an invoke grant");
    Ok(())
}

#[track_caller]
fn assert_rpc_denial_text(details: &str, what: &str) {
    assert_eq!(details, "Access denied", "{what} must show only the denial");
}

/// The guest fixture returns its `rpc-error` as formatted text, so that text is all the guest
/// reads. An exact match checks both the denied kind and that no target detail follows it.
#[track_caller]
fn assert_guest_rpc_denial<T: std::fmt::Debug + PartialEq>(result: &Result<T, String>, what: &str) {
    assert_eq!(
        result,
        &Err("RpcError::Denied(\"Access denied\")".to_string()),
        "{what} must give the guest only the denial"
    );
}

/// A caller that keeps an RPC handle to a `GolemHostApi` target while the revocation of its root
/// card waits in its queue, with the settled oplogs of both agents from before the revocation.
struct RevokedKeptRpcHandle {
    test: ScopeCardTest,
    component: ComponentDto,
    caller: ParsedAgentKey,
    caller_worker: OwnedAgentId,
    target_worker: OwnedAgentId,
    root_card_id: CardId,
    caller_before: Vec<PublicOplogEntryWithIndex>,
    target_before: Vec<PublicOplogEntryWithIndex>,
}

/// Starts a caller on the executor of `test` that creates, calls and keeps an RPC handle to a
/// `GolemHostApi` target, then revokes the root card of the caller and queues the revocation. The
/// next call through the handle reaches its admission after the revocation applies.
async fn revoke_a_caller_that_keeps_an_rpc_handle(
    test: ScopeCardTest,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<RevokedKeptRpcHandle> {
    let executor = &test.executor;
    let component = executor
        .component_dep(&test.context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "denial-caller");
    let target = agent_key!("GolemHostApi", "denial-target");
    let target_worker = crate::agent::keyed_agent_id(component.environment_id, &target);
    let (root_card_id, caller_worker) =
        start_card_agent(executor, &test.authority, &component, &caller).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &caller,
                "keep_agent_rpc",
                data_value!("GolemHostApi", "denial-target", "get_self_uri"),
            )
            .await?,
        Ok(()),
        "target creation and invocation must succeed before revocation"
    );
    let caller_before = settled_oplog(executor, &caller_worker).await?;
    let target_before = settled_oplog(executor, &target_worker).await?;
    revoke_and_queue(executor, &test.authority, &caller_worker, root_card_id).await?;
    Ok(RevokedKeptRpcHandle {
        test,
        component,
        caller,
        caller_worker,
        target_worker,
        root_card_id,
        caller_before,
        target_before,
    })
}

/// Revokes the root card of a caller that keeps an RPC handle, then calls the target through the
/// handle with `invoke-and-await`. The guest, the public oplog and the stored oplog must show
/// only `Access denied`, and the target must not receive the invocation.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn outbound_rpc_call_denial_omits_target_details(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let revoked = revoke_a_caller_that_keeps_an_rpc_handle(
        ScopeCardTest::start(deps, last_unique_id).await?,
        host_api_tests,
    )
    .await?;
    let executor = &revoked.test.executor;

    let result = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &revoked.component,
            &revoked.caller,
            "kept_agent_rpc_invoke_and_await_result",
            data_value!("get_self_uri"),
        )
        .await?;

    let caller_after = settled_oplog(executor, &revoked.caller_worker).await?;
    let starts = caller_after[revoked.caller_before.len()..].starts_of(RPC_INVOKE_AND_AWAIT);
    assert_eq!(starts.len(), 1, "the denied call must reach its admission");
    let start_index = starts[0].oplog_index;
    let PublicOplogEntry::Start(start) = &starts[0].entry else {
        unreachable!("starts_of returns Start entries")
    };
    let request = HostRequestGolemRpcInvoke::from_value(
        start
            .request
            .as_ref()
            .expect("the denied call must retain its request")
            .value(),
    )?;
    assert_eq!(
        (request.remote_agent_id, request.method_name),
        (revoked.target_worker.agent_id, "get_self_uri".to_string()),
        "the denied call must name the kept target and method"
    );
    assert!(
        cascade_index(&caller_after, revoked.root_card_id)
            .expect("the root revocation must be applied")
            < start_index,
        "the root revocation must apply before the admission of the call"
    );

    assert_guest_rpc_denial(&result, "the denied call");
    assert_rpc_denial_text(
        start
            .denial
            .as_deref()
            .expect("the public Start must record the denial"),
        "the public Start",
    );
    let Err(SerializableRpcError::Denied { details }) = caller_after
        .call(start_index)
        .end_response::<PublicRpcResponse>()?
        .result
    else {
        panic!("the public End must keep the denied kind")
    };
    assert_rpc_denial_text(&details, "the public End");

    let stored = executor.stored_oplog(&revoked.caller_worker.agent_id).await;
    let OplogEntry::Start { denial, .. } = &stored[(start_index.as_u64() - 1) as usize] else {
        panic!("the stored entry must be the same Start")
    };
    assert_rpc_denial_text(
        denial
            .as_deref()
            .expect("the stored Start must record the denial"),
        "the stored Start",
    );
    let ends: Vec<_> = stored
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::End {
                start_index: index,
                response,
                ..
            } if *index == start_index => Some(response),
            _ => None,
        })
        .collect();
    assert_eq!(ends.len(), 1, "the denied call must record exactly one End");
    let HostResponse::GolemRpcInvokeAndAwait(response) = executor
        .stored_payload(
            &revoked.caller_worker.agent_id,
            ends[0]
                .clone()
                .expect("the stored End must retain its response"),
        )
        .await?
    else {
        panic!("the stored End must hold an invoke-and-await response")
    };
    let Err(SerializableRpcError::Denied { details }) =
        response.result.into_inline().map_err(anyhow::Error::msg)?
    else {
        panic!("the stored End must keep the denied kind")
    };
    assert_rpc_denial_text(&details, "the stored End");

    let target_after = settled_oplog(executor, &revoked.target_worker).await?;
    assert_eq!(
        target_after[revoked.target_before.len()..].count_of(|entry| matches!(
            entry,
            PublicOplogEntry::PendingAgentInvocation(_)
                | PublicOplogEntry::AgentInvocationStarted(_)
        )),
        0,
        "the denied call must not enqueue or start a target invocation"
    );
    OplogShape::of(&caller_after).assert_settled();
    OplogShape::of(&target_after).assert_settled();
    Ok(())
}

/// Revokes the root card of a caller that keeps an RPC handle, then schedules a call of the
/// target through the handle. The guest, the public oplog and the stored oplog must show only
/// `Access denied`, and the target must not receive the scheduled invocation.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn outbound_rpc_schedule_denial_omits_target_details(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let revoked = revoke_a_caller_that_keeps_an_rpc_handle(
        ScopeCardTest::start(deps, last_unique_id).await?,
        host_api_tests,
    )
    .await?;
    let executor = &revoked.test.executor;

    let result = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &revoked.component,
            &revoked.caller,
            "kept_agent_rpc_schedule_result",
            data_value!("get_self_uri"),
        )
        .await?;

    let caller_after = settled_oplog(executor, &revoked.caller_worker).await?;
    let starts = caller_after[revoked.caller_before.len()..].starts_of(RPC_SCHEDULE);
    assert_eq!(
        starts.len(),
        1,
        "the denied schedule must reach its admission"
    );
    let start_index = starts[0].oplog_index;
    let PublicOplogEntry::Start(start) = &starts[0].entry else {
        unreachable!("starts_of returns Start entries")
    };
    let request = HostRequestGolemRpcScheduledInvocation::from_value(
        start
            .request
            .as_ref()
            .expect("the denied schedule must retain its request")
            .value(),
    )?;
    assert_eq!(
        (request.remote_agent_id, request.method_name),
        (revoked.target_worker.agent_id, "get_self_uri".to_string()),
        "the denied schedule must name the kept target and method"
    );
    assert!(
        cascade_index(&caller_after, revoked.root_card_id)
            .expect("the root revocation must be applied")
            < start_index,
        "the root revocation must apply before the admission of the schedule"
    );

    assert_guest_rpc_denial(&result, "the denied schedule");
    assert_rpc_denial_text(
        start
            .denial
            .as_deref()
            .expect("the public Start must record the denial"),
        "the public Start",
    );
    let Err(SerializableRpcError::Denied { details }) = caller_after
        .call(start_index)
        .end_response::<HostResponseGolemRpcInvocationAccepted>()?
        .result
    else {
        panic!("the public End must keep the denied kind")
    };
    assert_rpc_denial_text(&details, "the public End");

    let stored = executor.stored_oplog(&revoked.caller_worker.agent_id).await;
    let OplogEntry::Start { denial, .. } = &stored[(start_index.as_u64() - 1) as usize] else {
        panic!("the stored entry must be the same Start")
    };
    assert_rpc_denial_text(
        denial
            .as_deref()
            .expect("the stored Start must record the denial"),
        "the stored Start",
    );
    let ends: Vec<_> = stored
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::End {
                start_index: index,
                response,
                ..
            } if *index == start_index => Some(response),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends.len(),
        1,
        "the denied schedule must record exactly one End"
    );
    let HostResponse::GolemRpcInvocationAccepted(response) = executor
        .stored_payload(
            &revoked.caller_worker.agent_id,
            ends[0]
                .clone()
                .expect("the stored End must retain its response"),
        )
        .await?
    else {
        panic!("the stored End must hold a schedule response")
    };
    let Err(SerializableRpcError::Denied { details }) = response.result else {
        panic!("the stored End must keep the denied kind")
    };
    assert_rpc_denial_text(&details, "the stored End");

    let target_after = settled_oplog(executor, &revoked.target_worker).await?;
    assert_eq!(
        target_after[revoked.target_before.len()..].count_of(|entry| matches!(
            entry,
            PublicOplogEntry::PendingAgentInvocation(_)
                | PublicOplogEntry::AgentInvocationStarted(_)
        )),
        0,
        "the denied schedule must not enqueue or start a target invocation"
    );
    OplogShape::of(&caller_after).assert_settled();
    OplogShape::of(&target_after).assert_settled();
    Ok(())
}

/// A caller without an invoke grant creates an agent without a key. `create` checks the grant of
/// the caller on the new agent before it creates that agent, so it denies the call. The guest and
/// the recorded `End` must show only `Access denied`.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn outbound_rpc_create_denial_omits_target_details(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "create-denial-caller");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;

    let created = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "outbound_agent_rpc_create_unkeyed_result",
            data_value!("GolemHostApi", "create-denial-target"),
        )
        .await?;

    assert_guest_rpc_denial(&created, "the denied creation");
    let caller_oplog = settled_oplog(&executor, &caller_worker).await?;
    let starts = caller_oplog.starts_of(RPC_CREATE);
    assert_eq!(starts.len(), 1, "the denied creation must record its call");
    let Err(SerializableRpcError::Denied { details }) = caller_oplog
        .call(starts[0].oplog_index)
        .end_response::<HostResponseGolemRpcCreated>()?
        .result
    else {
        panic!("the creation End must keep the denied kind")
    };
    assert_rpc_denial_text(&details, "the creation End");
    OplogShape::of(&caller_oplog).assert_settled();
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "durable-rpc-denial-caller");
    let target = agent_key!("GolemHostApi", "durable-rpc-denial-target");
    let target_id = crate::agent::keyed_agent_id(component.environment_id, &target);
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let invocation_key = IdempotencyKey::fresh();
    let params = data_value!("GolemHostApi", "durable-rpc-denial-target", "get_self_uri");

    let denied = executor
        .invoke_and_await_typed_with_key::<Result<(), String>>(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params.clone(),
        )
        .await?;
    assert_guest_rpc_denial(&denied, "the denied creation");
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
    let creation_starts = caller_oplog.starts_of(RPC_UPSERT);
    assert_eq!(creation_starts.len(), 1);
    let PublicOplogEntry::Start(creation) = &creation_starts[0].entry else {
        unreachable!("starts_of returns Start entries")
    };
    let creation_request = creation
        .request
        .as_ref()
        .expect("creation Start must persist its target");
    let creation_request = HostRequestGolemRpcCreate::from_value(creation_request.value())?;
    assert_eq!(creation_request.remote_agent_id, target_id.agent_id);
    let creation_response = caller_oplog
        .call(creation_starts[0].oplog_index)
        .end_response::<HostResponseGolemRpcCreate>()
        .expect("creation denial must have a durable End response");
    let Err(SerializableRpcError::Denied { details }) = &creation_response.result else {
        panic!("the creation End must keep the denied kind")
    };
    assert_rpc_denial_text(details, "the creation End");
    assert!(
        caller_oplog.starts_of(RPC_INVOKE_AND_AWAIT).is_empty(),
        "a denied creation must not open the invocation durable call"
    );
    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_typed_with_key::<Result<(), String>>(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params,
        )
        .await?;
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
        replayed_caller_oplog.starts_of(RPC_UPSERT).len(),
        1,
        "replay must consume the recorded denial without appending another creation decision"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn rpc_upsert_observes_revocation_during_its_type_prelude(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        overrides.with_component_service_outage(&outage)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "upsert-revoked-during-prelude");
    let (root, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let target = executor.keyed_agent_id(
        component.environment_id,
        &agent_key!("GolemHostApi", "upsert-revoked-target"),
    )?;
    let gate = outage.gate_cached_metadata();
    let key = IdempotencyKey::fresh();
    let params = data_value!("GolemHostApi", "upsert-revoked-target", "get_self_uri");
    let request = executor
        .invocation(&component, "outbound_agent_rpc_invoke_and_await_result")
        .on_agent(&worker)
        .with_component_id()
        .input(params.clone())?
        .idempotency_key(&key)
        .with_request_key()
        .mode(AgentInvocationMode::Schedule)
        .build()?;
    executor.invoke_agent_session(request).await?;
    within(GATE_TIMEOUT, "upsert type prelude", gate.entered).await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(prefix.starts_of(RPC_RESOLVE_AGENT_TYPE).len(), 1);
    assert!(prefix.starts_of(RPC_UPSERT).is_empty());
    revoke_and_queue(&executor, &authority, &worker, root).await?;
    let _ = gate.release.send(());
    let result = executor
        .invoke_and_await_agent_by_id(
            &component,
            &worker,
            Some(&key),
            "outbound_agent_rpc_invoke_and_await_result",
            params,
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_guest_error(
        &result,
        denied,
        "revocation during preparation must deny upsert",
    );
    assert!(executor.get_worker_metadata_opt(&target).await?.is_none());
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of(RPC_UPSERT);
    assert_eq!(starts.len(), 1);
    let response = history
        .call(starts[0].oplog_index)
        .end_response::<HostResponseGolemRpcCreate>()?;
    assert!(matches!(
        response.result,
        Err(SerializableRpcError::Denied { .. })
    ));
    assert!(history.starts_of(RPC_INVOKE_AND_AWAIT).is_empty());
    Ok(())
}

#[test]
#[timeout("2m")]
async fn rpc_upsert_rejects_invalid_preludes_without_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "upsert-invalid-preludes");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    for (name, expected) in [
        ("UnknownUpsertType", RemoteAgentErrorKind::InvalidType),
        ("TcpGc", RemoteAgentErrorKind::InvalidInput),
    ] {
        let result = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &caller,
                "outbound_agent_rpc_invoke_and_await_result",
                data_value!(name, "missing-early-argument", "get_self_uri"),
            )
            .await?;
        assert_remote_agent_error(&result, expected, "an invalid upsert prelude");
    }
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(history.starts_of(RPC_UPSERT).is_empty());
    let preludes = history.starts_of(RPC_RESOLVE_AGENT_TYPE);
    assert_eq!(preludes.len(), 2);
    for prelude in preludes {
        let call = history.call(prelude.oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.discards.is_empty());
    }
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "wallet-revocation-caller");
    let (root_card_id, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;

    assert_eq!(
        executor
            .invoke_and_await_typed::<Option<String>>(
                &component,
                &caller,
                "derive_from_wallet_denial",
                data_value!(),
            )
            .await?,
        None,
        "the cached surface must initially authorize wallet derivation"
    );

    revoke_and_queue(&executor, &authority, &caller_worker, root_card_id).await?;

    let denial = executor
        .invoke_and_await_typed::<Option<String>>(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?
        .expect("the queued revocation must deny wallet derivation");
    assert!(
        denial.contains("NotPermitted") && denial.contains("card:derive is not permitted"),
        "unexpected wallet derivation denial: {denial}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let caller_worker = crate::agent::keyed_agent_id(component.environment_id, &caller);
    let replayed_denial = executor
        .invoke_and_await_typed::<Option<String>>(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?;
    assert!(
        replayed_denial.is_some(),
        "the caller must replay its earlier denials and stay denied after recovery"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        cascade_index(&oplog, root_card_id).is_some(),
        "the caller must apply the revocation of its root card"
    );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&["card(*) @ * : revoke : *"]),
        )
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "stale-revoke-authority-caller");
    let (authority_card_id, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_card = registry_test_card();
    let target_card_id = target_card.card_id();
    authority.add_card(target_card.clone());
    executor
        .queue_card_install(&caller_worker.agent_id, target_card)
        .await?;
    let held = hold_invocation(
        &executor,
        &component,
        &caller,
        &caller,
        "revoke_card_after_promise_is_denied",
        |release| data_value!(SchemaCardId::from(target_card_id.0), release),
    )
    .await?;
    executor
        .wait_for_status(&caller_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;

    authority.reset_check_cards_count();
    revoke_and_queue(&executor, &authority, &caller_worker, authority_card_id).await?;

    assert!(
        held.release_and_await::<bool>(&executor, &component, &caller)
            .await?,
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
        .invoke_and_await_typed::<bool>(
            &component,
            &caller,
            "has_card",
            data_value!(SchemaCardId::from(target_card_id.0)),
        )
        .await?;
    assert!(
        target_is_still_installed,
        "the denied target must remain installed"
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        cascade_index(&oplog, authority_card_id).is_some(),
        "the caller must apply the revocation of its authority card"
    );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("EphemeralScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "EphemeralScopeCardAgent",
            parse_grants(&["card(*) @ * : revoke : *"]),
        )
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "accessor-revocation-caller");
    let (root_card_id, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &caller,
            "create_release_promise",
            data_value!(),
        )
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;

    revoke_and_queue(&executor, &authority, &caller_worker, root_card_id).await?;
    assert!(
        executor
            .invoke_and_await_typed::<bool>(
                &component,
                &caller,
                "await_release",
                data_value!(release)
            )
            .await?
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
    let cascade_index = cascade_index(&oplog, root_card_id)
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "accessor-install-revoke-order");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &caller,
            "create_release_promise",
            data_value!(),
        )
        .await?;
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
            .invoke_and_await_typed::<bool>(
                &component,
                &caller,
                "await_release",
                data_value!(release)
            )
            .await?
    );

    let wallet_card_count = executor
        .invoke_and_await_typed::<u32>(&component, &caller, "wallet_card_count", data_value!())
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "audit-recovery-after-hint");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &caller,
            "create_release_promise",
            data_value!(),
        )
        .await?;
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
        within(GATE_TIMEOUT, "the next call End gate", gate.entered()).await?;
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
    let executor = executor.crash_at_gate(gate).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &release, vec![1])
        .await?;
    executor
        .invoke_and_await_typed_with_key::<SchemaCardId>(
            &component,
            &caller,
            &key,
            "derive_before_promise",
            data_value!(release),
        )
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &queued,
            "wallet_card_count",
            data_value!(),
        )
        .await?;
    let executor = executor.restart(Teardown::Shutdown).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "wallet_card_count", data_value!())
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(authority.create_card_count.load(Ordering::SeqCst), 1);
    assert_eq!(entries.call(start).ends.len(), 1);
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "wallet-replay-caller");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &caller,
        &caller,
        "derive_before_promise",
        |release| data_value!(release),
    )
    .await?;
    executor
        .wait_for_status(&caller_worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;
    authority.reset_check_cards_count();
    let _derived_card_id = held
        .release_and_await::<SchemaCardId>(&executor, &component, &caller)
        .await?;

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
        .invoke_and_await_typed::<Option<String>>(
            &component,
            &caller,
            "derive_from_wallet_denial",
            data_value!(),
        )
        .await?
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
    let service = Arc::new(TestEnvironmentStateService::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        overrides.with_environment_state(&service)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("tool-card-replay")
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&["tool(*/*/*/*) @ * : invoke : *"]),
        )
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
        let name = ToolName::try_from("tool").unwrap();
        let definition = &mut state
            .registered_tools
            .get_mut(&name)
            .unwrap()
            .registration
            .definition;
        definition.commands.nodes[0]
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
            .tool_declaration_middleware_chains
            .get_mut(&name)
            .unwrap()
            .effective_definition = definition.clone();
        state
    };
    service.deploy_tools(&component, state(1, "path"));
    let caller = agent_key!("ScopeCardAgent", "tool-cards");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &caller,
        &caller,
        "derive_tool_cards_before_promise",
        |release| data_value!("test@golem/test-app/test-env/tool".to_string(), release),
    )
    .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, LONG_SUSPEND_TIMEOUT)
        .await?;
    assert_eq!(
        service.tool_deployment_calls(),
        3,
        "one definition observation per derivation, shared across all four bounds"
    );
    let created_count = authority.create_card_count.load(Ordering::SeqCst);
    assert_eq!(created_count, 3);

    service.deploy_tools(&component, state(2, "output"));
    let executor = executor.restart(Teardown::Drop).await?;
    let resources = held
        .release_and_await::<Vec<String>>(&executor, &component, &caller)
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "authorization-cost-caller");
    let target_name = "authorization-cost-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    start_card_agent(&executor, &authority, &component, &caller).await?;
    executor.start_agent(&component.id, target).await?;

    authority.reset_check_cards_count();
    let wallet_card_count = executor
        .invoke_and_await_typed::<u32>(&component, &caller, "wallet_card_count", data_value!())
        .await?;
    assert_eq!(wallet_card_count, 1);
    let introspection_checks = authority.check_cards_count();
    assert!(introspection_checks > 0);

    authority.reset_check_cards_count();
    assert!(
        executor
            .invoke_and_await_typed::<bool>(
                &component,
                &caller,
                "authorize_repeatedly",
                data_value!(5u32),
            )
            .await?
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
            .invoke_and_await_typed::<bool>(
                &component,
                &caller,
                "repeated_scope_inspection_through_default_scope_card",
                data_value!(target_name, 0u32),
            )
            .await?
    );
    let scope_admission_checks = authority.check_cards_count();
    assert!(scope_admission_checks > 0);

    authority.reset_check_cards_count();
    assert!(
        executor
            .invoke_and_await_typed::<bool>(
                &component,
                &caller,
                "repeated_scope_inspection_through_default_scope_card",
                data_value!(target_name, 5u32),
            )
            .await?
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "permission-denial");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation_key = IdempotencyKey::fresh();

    let denied = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_guest_error(
        &denied,
        access_denied,
        "network access must default to deny",
    );
    assert_no_connection(
        &listener,
        NO_CONNECTION_WINDOW,
        "a denied connect must not reach the TCP backend",
    )
    .await;

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let connect_start = oplog
        .starts_of(P3_TCP_CONNECT)
        .first()
        .expect("denial must have a durable connect Start")
        .oplog_index;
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

    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;
    authority.reset_check_cards_count();
    let replayed = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_eq!(replayed, denied);
    assert_no_connection(
        &listener,
        NO_CONNECTION_WINDOW,
        "replaying a denied connect must not reach the TCP backend",
    )
    .await;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
        // Establish completed history without adding a host call before connect in the guest.
        let prior = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &caller,
                "tcp_collect_p3",
                data_value!(port),
            )
            .await?;
        assert_guest_error(&prior, access_denied, "the connect must be denied");
        let denied = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &caller,
                "tcp_collect_p3",
                data_value!(port),
            )
            .await?;
        assert_guest_error(&denied, access_denied, "the connect must be denied");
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
                        if params.function_name == P3_TCP_CONNECT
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
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &caller,
                "tcp_collect_p3",
                data_value!(port),
            )
            .await?;
        assert_guest_error(&fresh, access_denied, "the connect must be denied");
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
                        if params.function_name == P3_TCP_CONNECT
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "p2-tcp-permission-denial");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation_key = IdempotencyKey::fresh();

    let denied = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "probe_p2",
            data_value!("tcp-start-connect", "", port, Vec::<u8>::new()),
        )
        .await?;
    assert_guest_error(
        &denied,
        |error| normalized_error_contains(error, "accessdenied"),
        "a P2 TCP connect without a grant must return AccessDenied",
    );
    assert_no_connection(
        &listener,
        NO_CONNECTION_WINDOW,
        "a denied connect must not reach the TCP backend",
    )
    .await;

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let check_start = oplog
        .starts_of("sockets::tcp::permissions::check-connect")
        .first()
        .expect("the denied connect must record its permission check")
        .oplog_index;
    let check_response = oplog
        .call(check_start)
        .end_response::<HostResponsePermissionCheck>()
        .expect("the permission check recorded at {check_start} must be complete");
    assert!(
        check_response.result.is_err(),
        "the permission check must record the denial"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "probe_p2",
            data_value!("tcp-start-connect", "", port, Vec::<u8>::new()),
        )
        .await?;
    assert_eq!(replayed, denied);
    // Replay runs the guest again; a denial replayed as allowed would connect now.
    let after_restart = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "probe_p2",
            data_value!("resolve-addresses", "localhost", 0u16, Vec::<u8>::new()),
        )
        .await?;
    assert!(
        after_restart.is_err(),
        "the new probe must be denied, got {after_restart:?}"
    );
    assert_no_connection(
        &listener,
        NO_CONNECTION_AFTER_REPLAY_WINDOW,
        "replaying a denied connect must not reach the TCP backend",
    )
    .await;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .store()
        .await?;
    let caller = agent_key!("Networking", "udp-permission-replay");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let port = receiver.local_addr()?.port();
    for operation in ["udp-stream-send", "udp-unconnected-send"] {
        let result = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &caller,
                "probe_p2",
                data_value!(operation, "", port, vec![42u8]),
            )
            .await?;
        assert_guest_error(
            &result,
            |error| normalized_error_contains(error, "accessdenied"),
            "a P2 UDP operation without a grant must be denied",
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

    let executor = executor.restart(Teardown::Drop).await?;
    // A new invocation reconstructs both denied operations before doing any new work.
    let result = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "probe_p2",
            data_value!("resolve-addresses", "localhost", 0u16, Vec::<u8>::new()),
        )
        .await?;
    assert!(result.is_err());
    let mut datagram = [0; 64];
    assert!(
        tokio::time::timeout(NO_CONNECTION_WINDOW, receiver.recv(&mut datagram))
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

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .grant("Networking", [p3_tcp_permission(port)])
        .store()
        .await?;
    let caller = agent_key!("Networking", "permission-replay");
    let (root_card_id, caller_worker) =
        start_card_agent(&executor, &authority, &component, &caller).await?;
    let invocation_key = IdempotencyKey::fresh();

    let first = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_eq!(first, Ok("authorized".to_string()));
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);

    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;
    authority.reset_check_cards_count();
    let replayed = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &caller,
            &invocation_key,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_eq!(replayed, first);
    assert_eq!(
        connection_count.load(Ordering::SeqCst),
        1,
        "replay must not reconnect after authority was revoked"
    );

    let denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_guest_error(
        &denied,
        access_denied,
        "new work must observe the revocation",
    );
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);
    assert_eq!(authority.check_cards_count(), 1);

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        cascade_index(&oplog, root_card_id).is_some(),
        "the caller must apply the revocation of its root card"
    );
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

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_eq!(first, Ok("authorized".to_string()));
    assert_eq!(connection_count.load(Ordering::SeqCst), 1);

    tokio::time::sleep(
        (expiration - jiff::Timestamp::now())
            .try_into()
            .unwrap_or_default(),
    )
    .await;
    let denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &caller,
            "tcp_collect_p3",
            data_value!(port),
        )
        .await?;
    assert_guest_error(
        &denied,
        access_denied,
        "new work at the expiration boundary must be denied",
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .grant(
            "FileSystem",
            [filesystem_permission("write", "/admitted.txt")],
        )
        .store()
        .await?;
    let agent_id = agent_key!("FileSystem", "admitted-stream-replay");
    let (_, worker_id) = start_card_agent(&executor, &authority, &component, &agent_id).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &agent_id,
        &agent_id,
        "write_after_promise",
        |release| data_value!("/admitted.txt", "admitted", release),
    )
    .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;
    authority.reset_check_cards_count();

    let replayed = held
        .release_and_await::<Result<(), String>>(&executor, &component, &agent_id)
        .await?;
    assert_eq!(replayed, Ok(()));
    let admitted_contents = executor
        .get_file_contents(&worker_id, "/admitted.txt")
        .await?;
    assert_eq!(admitted_contents.as_ref(), b"admitted");

    let denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent_id,
            "write_zeroes_to_file_via_stream",
            data_value!("/denied.txt", 1u64),
        )
        .await?;
    assert_guest_error(
        &denied,
        |error| normalized_error_contains(error, "notpermitted"),
        "a new stream must observe revocation with a typed NotPermitted denial",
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let cache_bucket = "__golem_wasi_keyvalue_cache";
    let key = "admitted-vacancy";
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .grant(
            "KeyValue",
            [
                kv_permission("read", cache_bucket, key),
                kv_permission("write", cache_bucket, key),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("KeyValue", "admitted-cache-vacancy");
    let (root_card_id, worker_id) =
        start_card_agent(&executor, &authority, &component, &agent).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &agent,
        &agent,
        "cache_fill_after_promise",
        |release| data_value!(key, vec![1u8, 2, 3], release),
    )
    .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    revoke_and_queue(&executor, &authority, &worker_id, root_card_id).await?;

    let admitted = held
        .release_and_await::<Result<(), String>>(&executor, &component, &agent)
        .await?;
    assert_eq!(
        admitted,
        Ok(()),
        "an admitted cache vacancy must retain its permit through fill"
    );

    let denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "cache_probe",
            data_value!("get", key, Vec::<u8>::new()),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("BlobStore")
        .grant(
            "BlobStore",
            [
                blob_permission("read", "admitted-container.**"),
                blob_permission("write", "admitted-container.**"),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("BlobStore", "admitted-blob-read-stream");
    let (root_card_id, worker_id) =
        start_card_agent(&executor, &authority, &component, &agent).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                "blobstore_probe",
                data_value!("create-container", "admitted-container", "", "", ""),
            )
            .await?,
        Ok(())
    );
    let contents = vec![4u8, 5, 6];
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                "write_data_result",
                data_value!("admitted-container", "admitted-object", contents.clone()),
            )
            .await?,
        Ok(())
    );
    let held = hold_invocation(
        &executor,
        &component,
        &agent,
        &agent,
        "consume_data_after_promise",
        |release| data_value!("admitted-container", "admitted-object", release),
    )
    .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    revoke_and_queue(&executor, &authority, &worker_id, root_card_id).await?;

    let admitted = held
        .release_and_await::<Result<Vec<u8>, String>>(&executor, &component, &agent)
        .await?;
    assert_eq!(
        admitted,
        Ok(contents),
        "an admitted blob read stream must retain its permit while consumed"
    );

    let denied = executor
        .invoke_and_await_typed::<Result<Vec<u8>, String>>(
            &component,
            &agent,
            "get_data_result",
            data_value!("admitted-container", "admitted-object"),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .grant(
            "FileSystem",
            [
                filesystem_permission("write", "/source.txt"),
                filesystem_permission("delete", "/source.txt"),
            ],
        )
        .store()
        .await?;
    let agent_id = agent_key!("FileSystem", "rename-preflight");
    let (_, worker_id) = start_card_agent(&executor, &authority, &component, &agent_id).await?;

    let created = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent_id,
            "write_file",
            data_value!("/source.txt", "source"),
        )
        .await?;
    assert_eq!(created, Ok(()));

    let denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent_id,
            "rename_file",
            data_value!("/source.txt", "/destination.txt"),
        )
        .await?;
    assert_guest_error(
        &denied,
        |error| error.contains("not permitted"),
        "destination without write authority must be denied",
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "every-protected-filesystem-import");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    for preview in ["probe_p2", "probe_p3"] {
        for operation in PROTECTED_DESCRIPTOR_OPERATIONS {
            if preview == "probe_p3" && matches!(operation, "read" | "write") {
                continue;
            }
            let denied = executor
                .invoke_and_await_typed::<Result<(), String>>(
                    &component,
                    &agent,
                    preview,
                    data_value!(operation, "", format!("{preview}-{operation}")),
                )
                .await?;
            assert_guest_error(
                &denied,
                is_not_permitted,
                &format!("{preview} {operation} must return a typed NotPermitted denial"),
            );
        }
        for operation in PROTECTED_OPEN_OPERATIONS {
            let denied = executor
                .invoke_and_await_typed::<Result<(), String>>(
                    &component,
                    &agent,
                    preview,
                    data_value!(operation, format!("{preview}-{operation}"), ""),
                )
                .await?;
            assert_guest_error(
                &denied,
                is_not_permitted,
                &format!("{preview} {operation} must return a typed NotPermitted denial"),
            );
        }
    }

    let list_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("filesystem-open-list-denied")
        .without_default_host_permissions("FileSystem")
        .grant("FileSystem", [filesystem_permission("read", "/open-list")])
        .store()
        .await?;
    let list_agent = agent_key!("FileSystem", "open-list-denied");
    start_card_agent(&executor, &authority, &list_component, &list_agent).await?;
    for preview in ["probe_p2", "probe_p3"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &list_component,
                &list_agent,
                preview,
                data_value!("open-list", "open-list", ""),
            )
            .await?;
        assert_guest_error(
            &denied,
            is_not_permitted,
            &format!("{preview} open-list must preflight List in addition to Read"),
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_filesystem_grant_names_a_guest_file_by_its_escaped_path(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    // `/a\nb` is the escaped path of the file `a`, a newline, `b`, not of the file `a\nb`.
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .without_default_host_permissions("FileSystem")
        .grant("FileSystem", [filesystem_permission("write", "/a\\nb")])
        .store()
        .await?;
    let agent_id = agent_key!("FileSystem", "escaped-grant");
    start_card_agent(&executor, &authority, &component, &agent_id).await?;

    for preview in ["probe_p2", "probe_p3"] {
        for (path, permitted) in [("a\nb", true), ("a\\nb", false), ("a\nb", true)] {
            let result = executor
                .invoke_and_await_typed::<Result<(), String>>(
                    &component,
                    &agent_id,
                    preview,
                    data_value!("open-create", path, ""),
                )
                .await?;
            if permitted {
                assert_eq!(result, Ok(()), "{preview} must create {path:?}");
            } else {
                assert_guest_error(
                    &result,
                    is_not_permitted,
                    &format!("{preview} must refuse {path:?}, which the grant does not name"),
                );
            }
        }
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .add_rw_file(
            "FileSystem",
            "/mutable/entry.txt",
            "initial-file-system/files/foo.txt",
        )?
        .grant(
            "FileSystem",
            [
                filesystem_permission("read", "/mutable"),
                filesystem_permission("list", "/mutable"),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "denials-replay-after-restart");
    let (_, worker_id) = start_card_agent(&executor, &authority, &component, &agent).await?;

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
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                preview,
                data_value!(*operation, path.clone(), other.clone()),
            )
            .await?;
        assert_guest_error(
            &denied,
            is_not_permitted,
            &format!("{preview} {operation} must return a typed NotPermitted denial"),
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

    let executor = executor.restart(Teardown::Drop).await?;
    // The new invocation replays every recorded denial first.
    let after_restart = within(
        LONG_WAIT_TIMEOUT,
        "the replay of the recorded denials",
        executor.invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "probe_p3",
            data_value!("stat-at", "", "after-restart"),
        ),
    )
    .await??;
    assert_guest_error(
        &after_restart,
        is_not_permitted,
        "a new stat-at after the replay must be denied",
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let cache_bucket = "__golem_wasi_keyvalue_cache";
    let key = "probe-key";
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .grant(
            "KeyValue",
            [
                kv_permission("read", "probe-store", key),
                kv_permission("read", cache_bucket, key),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("KeyValue", "denied-call-without-end");
    let (_, worker_id) = start_card_agent(&executor, &authority, &component, &agent).await?;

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
            .invoke_and_await_typed::<Result<(), String>>(&component, &agent, method, params)
            .await?;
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
            .invoke_and_await_typed::<Result<Option<Vec<u8>>, String>>(
                &component,
                &agent,
                "get_result",
                data_value!(bucket, key),
            )
            .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .add_rw_file(
            "FileSystem",
            "/read.txt",
            "initial-file-system/files/foo.txt",
        )?
        .grant("FileSystem", [filesystem_permission("read", "/read.txt")])
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "p2-read-capabilities");
    start_card_agent(&executor, &authority, &component, &agent).await?;
    let result = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "probe_p2",
            data_value!("read-capabilities", "/read.txt", "foo\n"),
        )
        .await?;
    assert_eq!(result, Ok(()));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mutable_directory_without_delete_policy_denies_write_and_delete(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_mutable_directory_delete_policy(last_unique_id, deps, host_api_tests, false).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mutable_directory_with_delete_policy_allows_delete_but_not_write(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_mutable_directory_delete_policy(last_unique_id, deps, host_api_tests, true).await
}

async fn assert_mutable_directory_delete_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    allow_delete: bool,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        let write = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                preview,
                data_value!("open-write", "/mutable/entry.txt", ""),
            )
            .await?;
        assert_guest_error(&write, is_not_permitted, preview);
        let delete = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                preview,
                data_value!("unlink-file-at-mutable", "/mutable", "entry.txt"),
            )
            .await?;
        if allow_delete {
            assert_eq!(delete, Ok(()), "{preview}");
            assert!(
                executor
                    .get_file_contents(&worker, "/mutable/entry.txt")
                    .await
                    .is_err()
            );
        } else {
            assert_guest_error(&delete, is_not_permitted, preview);
            assert_eq!(
                executor
                    .get_file_contents(&worker, "/mutable/entry.txt")
                    .await?
                    .as_ref(),
                b"foo\n"
            );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("FileSystem")
        .grant(
            "FileSystem",
            parse_grants(&[
                "filesystem(?agent) @ * : write : /owned.txt",
                "filesystem(other/shop/prod/other/FileSystem(*)) @ * : write : /foreign.txt",
            ]),
        )
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "owner-isolation");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;

    let allowed = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "write_file",
            data_value!("/owned.txt", "owned"),
        )
        .await?;
    assert_eq!(allowed, Ok(()));

    let denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "write_file",
            data_value!("/foreign.txt", "foreign"),
        )
        .await?;
    assert_guest_error(
        &denied,
        |error| error.contains("not permitted"),
        "a grant for another owner must not authorize this filesystem",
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

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .grant("Networking", [p3_tcp_permission(allowed_port)])
        .store()
        .await?;
    let agent = agent_key!("Networking", "concurrent-permissions");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    let (allowed, denied) = executor
        .invoke_and_await_typed::<(Result<String, String>, Result<String, String>)>(
            &component,
            &agent,
            "tcp_collect_two_p3",
            data_value!(allowed_port, denied_port),
        )
        .await?;
    assert_eq!(allowed, Ok("allowed".to_string()));
    assert_guest_error(
        &denied,
        access_denied,
        "the concurrent ungranted connection must be denied",
    );
    assert_eq!(allowed_connections.load(Ordering::SeqCst), 1);
    assert_no_connection(
        &denied_listener,
        NO_CONNECTION_WINDOW,
        "the denied concurrent connection must not reach its backend",
    )
    .await;
    server.abort();
    Ok(())
}

/// Starts an executor and stores a component whose network, HTTP and WebSocket agents have
/// no default host permissions.
async fn start_protected_network_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<(ScopeCardTest, ComponentDto)> {
    let test = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = test
        .executor
        .component_dep(&test.context.default_environment_id, host_api_tests)
        .without_default_host_permissions("Networking")
        .without_default_host_permissions("RawWasiHttp")
        .without_default_host_permissions("WebsocketTest")
        .store()
        .await?;
    Ok((test, component))
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_network_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
    ) = start_protected_network_test(last_unique_id, deps, host_api_tests).await?;
    let networking = agent_key!("Networking", "every-protected-network-import");
    start_card_agent(&executor, &authority, &component, &networking).await?;
    for operation in [
        "resolve-addresses",
        "tcp-start-connect",
        "udp-stream-send",
        "udp-unconnected-send",
    ] {
        let denied = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &networking,
                "probe_p2",
                data_value!(operation, "localhost", 9u16, vec![1u8]),
            )
            .await?;
        assert_guest_error(
            &denied,
            |error| normalized_error_contains(error, "accessdenied"),
            &format!("P2 network {operation} must return AccessDenied"),
        );
    }
    let dns_denied = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &networking,
            "resolve_p3",
            data_value!("localhost"),
        )
        .await?;
    assert_guest_error(
        &dns_denied,
        |error| normalized_error_contains(error, "accessdenied"),
        "P3 DNS must return AccessDenied",
    );
    let tcp_denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &networking,
            "tcp_collect_p3",
            data_value!(9u16),
        )
        .await?;
    assert_guest_error(
        &tcp_denied,
        |error| normalized_error_contains(error, "accessdenied"),
        "P3 TCP connect must return AccessDenied",
    );
    for operation in ["udp-connect", "udp-send-unconnected"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &networking,
                "probe_udp_p3",
                data_value!(operation, 9u16, vec![1u8]),
            )
            .await?;
        assert_guest_error(
            &denied,
            |error| normalized_error_contains(error, "accessdenied"),
            &format!("P3 {operation} must return AccessDenied"),
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_http_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
    ) = start_protected_network_test(last_unique_id, deps, host_api_tests).await?;

    let http = agent_key!("RawWasiHttp", "every-protected-http-import");
    start_card_agent(&executor, &authority, &component, &http).await?;
    let p3_http_denied = executor
        .invoke_and_await_typed::<Result<u16, String>>(
            &component,
            &http,
            "dispatch_result",
            data_value!("127.0.0.1:9"),
        )
        .await?;
    assert_guest_error(
        &p3_http_denied,
        |error| normalized_error_contains(error, "httprequestdenied"),
        "P3 HTTP send must return HttpRequestDenied",
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn every_protected_websocket_import_enforces_permissions(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
    ) = start_protected_network_test(last_unique_id, deps, host_api_tests).await?;

    let websocket = agent_key!("WebsocketTest", "every-protected-websocket-import");
    start_card_agent(&executor, &authority, &component, &websocket).await?;
    let websocket_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &websocket,
            "connect_result",
            data_value!("ws://127.0.0.1:9"),
        )
        .await?;
    assert_guest_error(
        &websocket_denied,
        |error| normalized_error_contains(error, "denied"),
        "WebSocket connect must return a typed denial",
    );
    Ok(())
}

async fn a_keyvalue_denial_preserves_its_trace_through_repair_and_replay(
    operation: &'static str,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let cache_operation = operation.strip_prefix("cache_");
    let method = if cache_operation.is_some() {
        operation.to_string()
    } else {
        format!("kv_{operation}")
    };
    let provider_operation = if operation == "cache_get_or_set" {
        "get"
    } else {
        cache_operation.unwrap_or(operation)
    };
    let host_function = if let Some(operation) = cache_operation {
        format!("keyvalue::cache::{}", operation.replace('_', "-"))
    } else if matches!(
        operation,
        "get_many" | "get_keys" | "set_many" | "delete_many"
    ) {
        format!("keyvalue::eventual_batch::{operation}")
    } else {
        format!("keyvalue::eventual::{operation}")
    };
    for repair in [false, true] {
        let faults = KeyValueStorageFaults::default();
        let wrapped = faults.clone();
        let context = TestContext::new(last_unique_id);
        let ScopeCardTest {
            context,
            authority,
            executor,
        } = ScopeCardTest::start_with(deps, context, |overrides| TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new(move |inner| {
                Arc::new(FaultInjectingKeyValueStorage::new(inner, wrapped.clone()))
            })),
            ..overrides
        })
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .without_default_host_permissions("SharedTally")
            .grant(
                "SharedTally",
                vec![kv_permission(
                    if (operation == "cache_get_or_set" && repair)
                        || matches!(operation, "set_many" | "cache_set")
                    {
                        "write"
                    } else if operation == "delete_many" {
                        "delete"
                    } else {
                        "read"
                    },
                    if cache_operation.is_some() {
                        "__golem_wasi_keyvalue_cache"
                    } else {
                        "denied-store"
                    },
                    if matches!(operation, "cache_get_or_set" | "cache_delete") {
                        "denied-key"
                    } else {
                        "allowed-key"
                    },
                )],
            )
            .store()
            .await?;
        let agent = agent_key!("SharedTally", context.redis_prefix());
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        let key = IdempotencyKey::fresh();
        let args = if operation == "cache_set" {
            data_value!("denied-key".to_string(), vec![0u8, 255, 17], Some(73001u32))
        } else if cache_operation.is_some() {
            data_value!("denied-key".to_string())
        } else if operation == "get_keys" {
            data_value!("denied-store".to_string())
        } else if operation == "set_many" {
            data_value!(
                "denied-store".to_string(),
                vec![
                    ("allowed-key".to_string(), vec![0u8, 255, 17]),
                    ("denied-key".to_string(), vec![]),
                    ("allowed-key".to_string(), vec![3u8, 128]),
                ]
            )
        } else if operation == "set" {
            data_value!(
                "denied-store".to_string(),
                "denied-key".to_string(),
                vec![0u8, 255, 17]
            )
        } else if matches!(operation, "get_many" | "delete_many") {
            data_value!(
                "denied-store".to_string(),
                vec![
                    "allowed-key".to_string(),
                    "denied-key".to_string(),
                    "allowed-key".to_string()
                ]
            )
        } else {
            data_value!("denied-store".to_string(), "denied-key".to_string())
        };
        let denied = if matches!(operation, "exists" | "cache_exists") {
            let result: Result<bool, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args.clone())
                .await?;
            result.expect_err("exists must refuse")
        } else if matches!(operation, "get" | "cache_get" | "cache_get_or_set") {
            let result: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args.clone())
                .await?;
            result.expect_err("get must refuse")
        } else if operation == "get_many" {
            let result: Result<Vec<Option<Vec<u8>>>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args.clone())
                .await?;
            result.expect_err("mixed authorized and denied batch must refuse")
        } else if operation == "get_keys" {
            let result: Result<Vec<String>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args.clone())
                .await?;
            result.expect_err("Read permission must not authorize List")
        } else {
            let result: Result<(), String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args.clone())
                .await?;
            result.expect_err("set must refuse")
        };
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let prefix_end = entries
            .last()
            .expect("completed denial history")
            .oplog_index;
        let starts = entries.starts_of(&host_function);
        assert_eq!(starts.len(), 1);
        let start = starts[0].oplog_index;
        let PublicOplogEntry::Start(params) = &starts[0].entry else {
            unreachable!()
        };
        if operation == "cache_set" {
            let request = HostRequestKVCacheKeyValueAndTtl::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied cache set request")
                    .value(),
            )?;
            assert_eq!(request.key, "denied-key");
            assert_eq!(request.length, 3);
            assert_eq!(request.ttl_ms, Some(73001));
        } else if cache_operation.is_some() {
            let request = HostRequestKVCacheKey::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied cache request")
                    .value(),
            )?;
            assert_eq!(request.key, "denied-key");
        } else if operation == "set_many" {
            let request = HostRequestKVBucketAndKeySizePairs::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied batch write request")
                    .value(),
            )?;
            assert_eq!(request.bucket, "denied-store");
            assert_eq!(
                request.keys,
                vec![
                    ("allowed-key".to_string(), 3),
                    ("denied-key".to_string(), 0),
                    ("allowed-key".to_string(), 2)
                ]
            );
        } else if operation == "set" {
            let request = HostRequestKVBucketKeyAndSize::from_value(
                params.request.as_ref().expect("denied set request").value(),
            )?;
            assert_eq!(request.bucket, "denied-store");
            assert_eq!(request.key, "denied-key");
            assert_eq!(request.length, 3);
        } else if operation == "delete" {
            let request = HostRequestKVBucketAndKey::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied delete request")
                    .value(),
            )?;
            assert_eq!(request.bucket, "denied-store");
            assert_eq!(request.key, "denied-key");
        } else if matches!(operation, "get_many" | "delete_many") {
            let request = HostRequestKVBucketAndKeys::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied batch request")
                    .value(),
            )?;
            assert_eq!(request.bucket, "denied-store");
            assert_eq!(request.keys, ["allowed-key", "denied-key", "allowed-key"]);
        } else if operation == "get_keys" {
            let request = HostRequestKVBucket::from_value(
                params
                    .request
                    .as_ref()
                    .expect("denied keys request")
                    .value(),
            )?;
            assert_eq!(request.bucket, "denied-store");
        }
        let message = params.denial.as_ref().expect("recorded denial");
        let trace = if cache_operation.is_some() {
            message.to_string()
        } else {
            format!("key-value permission denied: {message}")
        };
        assert_eq!(
            denied,
            if operation == "exists" {
                format!("{trace:?}")
            } else {
                trace.clone()
            }
        );
        assert_eq!(
            if matches!(
                provider_operation,
                "exists" | "delete" | "get_keys" | "delete_many"
            ) {
                faults.calls(provider_operation)
            } else {
                faults.entity_calls(provider_operation, "custom")
            },
            0
        );
        if repair {
            executor
                .revert(
                    &worker,
                    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                        last_oplog_index: start,
                    }),
                )
                .await?;
        }
        authority.revoke();
        authority.reset_check_cards_count();
        let executor = executor.restart(Teardown::Drop).await?;
        assert_eq!(
            executor
                .invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!())
                .await?,
            0
        );
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SUSPEND_TIMEOUT)
            .await?;
        assert_eq!(
            authority.check_cards_count(),
            1,
            "only the replay-to-live transition may check wallet liveness"
        );
        assert_eq!(
            if matches!(
                provider_operation,
                "exists" | "delete" | "get_keys" | "delete_many"
            ) {
                faults.calls(provider_operation)
            } else {
                faults.entity_calls(provider_operation, "custom")
            },
            0,
            "refusal recovery must not enter storage"
        );
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(entries.starts_of(&host_function).len(), 1);
        let ends = entries
            .call(start)
            .ends
            .into_iter()
            .filter(|entry| !repair || entry.oplog_index > prefix_end)
            .collect::<Vec<_>>();
        assert_eq!(ends.len(), 1);
        let PublicOplogEntry::End(end) = &ends[0].entry else {
            unreachable!()
        };
        let value = end.response.as_ref().expect("denied read response").value();
        let recorded_error = if matches!(operation, "exists" | "cache_exists") {
            HostResponseKVDelete::from_value(value)?
                .result
                .expect_err("recorded exists denial")
        } else if matches!(operation, "get" | "cache_get") {
            HostResponseKVGet::from_value(value)?
                .result
                .expect_err("recorded get denial")
        } else if operation == "get_many" {
            HostResponseKVGetMany::from_value(value)?
                .result
                .expect_err("recorded get-many denial")
        } else if operation == "get_keys" {
            HostResponseKVKeys::from_value(value)?
                .result
                .expect_err("recorded keys denial")
        } else {
            HostResponseKVUnit::from_value(value)?
                .result
                .expect_err("recorded set denial")
        };
        assert_eq!(recorded_error, trace);
        if matches!(operation, "exists" | "cache_exists") {
            let result: Result<bool, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
                .await?;
            assert_eq!(result, Err(denied));
        } else if matches!(operation, "get" | "cache_get") {
            let result: Result<Option<Vec<u8>>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
                .await?;
            assert_eq!(result, Err(denied));
        } else if operation == "get_many" {
            let result: Result<Vec<Option<Vec<u8>>>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
                .await?;
            assert_eq!(result, Err(denied));
        } else if operation == "get_keys" {
            let result: Result<Vec<String>, String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
                .await?;
            assert_eq!(result, Err(denied));
        } else {
            let result: Result<(), String> = executor
                .invoke_and_await_typed_with_key(&component, &agent, &key, &method, args)
                .await?;
            assert_eq!(result, Err(denied));
        }
    }
    Ok(())
}

rust_guest_test!(
    keyvalue_exists_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("exists")
);
rust_guest_test!(
    keyvalue_get_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("get")
);
rust_guest_test!(
    keyvalue_set_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("set")
);
rust_guest_test!(
    keyvalue_delete_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("delete")
);
rust_guest_test!(
    keyvalue_get_many_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("get_many")
);
rust_guest_test!(
    keyvalue_get_keys_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("get_keys")
);
rust_guest_test!(
    keyvalue_set_many_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("set_many")
);
rust_guest_test!(
    keyvalue_delete_many_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("delete_many")
);
rust_guest_test!(
    keyvalue_cache_get_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("cache_get")
);
rust_guest_test!(
    keyvalue_cache_exists_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("cache_exists")
);
rust_guest_test!(
    keyvalue_cache_set_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("cache_set")
);
rust_guest_test!(
    keyvalue_cache_get_or_set_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("cache_get_or_set")
);
rust_guest_test!(
    keyvalue_cache_delete_denial_preserves_its_trace_through_repair_and_replay,
    a_keyvalue_denial_preserves_its_trace_through_repair_and_replay("cache_delete")
);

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
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    environment_state_service.set_agent_secret(string_secret(
        context.default_environment_id,
        "must-not-leak",
    ));
    let blob_reads = Arc::new(BlobContainerAttempts::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| TestExecutorOverrides {
        wrap_blob_storage: Some(blob_reads.clone().wrap_blob_storage()),
        ..overrides.with_environment_state(&environment_state_service)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("KeyValue")
        .without_default_host_permissions("BlobStore")
        .without_default_host_permissions("WasiConfig")
        .with_agent_config(
            "WasiConfig",
            config_entries(&[("k1", "private-1"), ("k2", "private-2")]),
        )
        .store()
        .await?;

    assert_protected_key_value_imports(&executor, &authority, &context, &component, host_api_tests)
        .await?;
    assert_protected_blobstore_imports(&executor, &authority, &context, &component, host_api_tests)
        .await?;
    assert_eq!(
        blob_reads.0.load(Ordering::SeqCst),
        0,
        "denied blobstore imports must not reach storage"
    );
    assert_protected_config_imports(&executor, &authority, &component).await?;
    assert_protected_secret_imports(&executor, &authority, &context, agent_sdk_rust).await?;
    Ok(())
}

#[derive(Debug, Default)]
struct BlobContainerAttempts(AtomicUsize);

#[async_trait]
impl BlobStorageDecorator for BlobContainerAttempts {
    async fn get_metadata_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BlobMetadata>> {
        if (matches!(
            op_label,
            "copy_object" | "move_object" | "delete_object" | "delete_objects"
        ) || (op_label == "write_data" && path.starts_with("mutation-container")))
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        inner
            .get_metadata_at(target_label, op_label, namespace, path)
            .await
    }

    async fn exists_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<ExistsResult> {
        if matches!(op_label, "container_exists" | "delete_container" | "clear")
            && matches!(&namespace, BlobStorageNamespace::CustomStorage { .. })
        {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        inner
            .exists_at(target_label, op_label, namespace, path)
            .await
    }
}

/// Every eventual, batch and cache KV import is denied, and a denied key rejects a whole batch.
async fn assert_protected_key_value_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    component: &ComponentDto,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let key_value = agent_key!("KeyValue", "every-protected-keyvalue-import");
    start_card_agent(executor, authority, component, &key_value).await?;
    for operation in ["get", "exists", "set", "delete"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
                &key_value,
                "eventual_probe",
                data_value!(operation, "probe-store", "probe-key", vec![1u8]),
            )
            .await?;
        assert!(denied.is_err(), "eventual {operation} must be denied");
    }
    for operation in ["get-many", "keys", "set-many", "delete-many"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
                &key_value,
                "eventual_batch_probe",
                data_value!(
                    operation,
                    "probe-store",
                    vec!["probe-key".to_string()],
                    vec![1u8]
                ),
            )
            .await?;
        assert!(denied.is_err(), "eventual-batch {operation} must be denied");
    }
    for operation in ["get", "exists", "set", "get-or-set", "delete"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
                &key_value,
                "cache_probe",
                data_value!(operation, "probe-key", vec![1u8]),
            )
            .await?;
        assert!(denied.is_err(), "cache {operation} must be denied");
    }

    let partial_kv_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("keyvalue-batch-preflight")
        .without_default_host_permissions("KeyValue")
        .grant(
            "KeyValue",
            [
                kv_permission("read", "atomic-store", "allowed-key"),
                kv_permission("write", "atomic-store", "allowed-key"),
            ],
        )
        .store()
        .await?;
    let partial_kv = agent_key!("KeyValue", "keyvalue-batch-preflight");
    start_card_agent(executor, authority, &partial_kv_component, &partial_kv).await?;
    let denied_batch = executor
        .invoke_and_await_typed::<Result<(), String>>(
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
        .await?;
    assert!(
        denied_batch.is_err(),
        "one denied key must reject the complete KV batch"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Option<Vec<u8>>, String>>(
                &partial_kv_component,
                &partial_kv,
                "get_result",
                data_value!("atomic-store", "allowed-key"),
            )
            .await?,
        Ok(None),
        "the admitted key must not be written when another batch key is denied"
    );
    Ok(())
}

/// Every blobstore and container import is denied without its verb, and a denied object rejects a whole delete batch.
async fn assert_protected_blobstore_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    component: &ComponentDto,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let blobstore = agent_key!("BlobStore", "every-protected-blobstore-import");
    start_card_agent(executor, authority, component, &blobstore).await?;
    for operation in [
        "create-container",
        "get-container",
        "delete-container",
        "container-exists",
        "copy-object",
        "move-object",
    ] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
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
            .await?;
        assert!(denied.is_err(), "blobstore {operation} must be denied");
    }

    let write_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-container-read-list-denied")
        .without_default_host_permissions("BlobStore")
        .grant("BlobStore", [blob_permission("write", "*.**")])
        .store()
        .await?;
    let write_agent = agent_key!("BlobStore", "blob-container-read-list-denied");
    start_card_agent(executor, authority, &write_component, &write_agent).await?;
    for operation in ["get-data", "has-object", "object-info", "list-objects"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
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
            .await?;
        assert!(denied.is_err(), "blob container {operation} must be denied");
    }
    let created = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &write_component,
            &write_agent,
            "blobstore_probe",
            data_value!("create-container", "mutation-container", "", "", ""),
        )
        .await?;
    assert_eq!(created, Ok(()));

    let read_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-container-write-delete-denied")
        .without_default_host_permissions("BlobStore")
        .grant(
            "BlobStore",
            [blob_permission("read", "mutation-container.**")],
        )
        .store()
        .await?;
    let read_agent = agent_key!("BlobStore", "blob-container-write-delete-denied");
    let (_, read_worker) =
        start_card_agent(executor, authority, &read_component, &read_agent).await?;
    for operation in ["write-data", "delete-object", "delete-objects", "clear"] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &read_component,
                &read_agent,
                "container_probe",
                data_value!(
                    operation,
                    "mutation-container",
                    "probe-object",
                    vec!["probe-object".to_string()],
                    vec![2u8, 5, 9, 17, 23]
                ),
            )
            .await?;
        assert!(denied.is_err(), "blob container {operation} must be denied");
    }
    let denied_history = executor
        .get_oplog(&read_worker, OplogIndex::INITIAL)
        .await?;
    let writes = denied_history.starts_of("blobstore::container::write_data");
    assert_eq!(writes.len(), 1);
    let PublicOplogEntry::Start(write) = &writes[0].entry else {
        unreachable!("starts_of returns Start entries")
    };
    assert!(write.denial.is_some());
    let request = HostRequestBlobStoreWriteData::from_value(
        write
            .request
            .as_ref()
            .expect("denied writes retain their request")
            .value(),
    )?;
    assert_eq!(request.length, 5);
    assert_eq!(request.container, "mutation-container");
    assert_eq!(request.object, "probe-object");

    let seeded_blob_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-delete-batch-preflight-seed")
        .without_default_host_permissions("BlobStore")
        .grant(
            "BlobStore",
            [
                blob_permission("read", "atomic-container.**"),
                blob_permission("write", "atomic-container.**"),
            ],
        )
        .store()
        .await?;
    let seeded_blob = agent_key!("BlobStore", "blob-delete-batch-preflight-seed");
    start_card_agent(executor, authority, &seeded_blob_component, &seeded_blob).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &seeded_blob_component,
                &seeded_blob,
                "blobstore_probe",
                data_value!("create-container", "atomic-container", "", "", ""),
            )
            .await?,
        Ok(())
    );
    for (object, contents) in [("allowed-object", vec![1u8]), ("denied-object", vec![2u8])] {
        assert_eq!(
            executor
                .invoke_and_await_typed::<Result<(), String>>(
                    &seeded_blob_component,
                    &seeded_blob,
                    "write_data_result",
                    data_value!("atomic-container", object, contents),
                )
                .await?,
            Ok(())
        );
    }

    for (operation, missing) in [
        ("copy-object", "read"),
        ("copy-object", "write"),
        ("move-object", "read"),
        ("move-object", "delete"),
        ("move-object", "write"),
    ] {
        let grants = [
            ("read", "atomic-container.allowed-object"),
            ("delete", "atomic-container.allowed-object"),
            ("write", "atomic-container.denied-object"),
        ]
        .into_iter()
        .filter(|(verb, _)| *verb != missing)
        .map(|(verb, path)| blob_permission(verb, path));
        let denied_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .unique()
            .without_default_host_permissions("BlobStore")
            .grant("BlobStore", grants)
            .store()
            .await?;
        let denied_agent = agent_key!("BlobStore", format!("{operation}-without-{missing}"));
        start_card_agent(executor, authority, &denied_component, &denied_agent).await?;
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &denied_component,
                &denied_agent,
                "blobstore_probe",
                data_value!(
                    operation,
                    "atomic-container",
                    "allowed-object",
                    "atomic-container",
                    "denied-object"
                ),
            )
            .await?;
        assert!(denied.is_err(), "{operation} requires {missing}");
        for (object, contents) in [("allowed-object", vec![1u8]), ("denied-object", vec![2u8])] {
            assert_eq!(
                executor
                    .invoke_and_await_typed::<Result<Vec<u8>, String>>(
                        &seeded_blob_component,
                        &seeded_blob,
                        "get_data_result",
                        data_value!("atomic-container", object),
                    )
                    .await?,
                Ok(contents),
                "a refused {operation} must change neither object"
            );
        }
    }

    let partial_blob_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("blob-delete-batch-preflight")
        .without_default_host_permissions("BlobStore")
        .grant(
            "BlobStore",
            [
                blob_permission("read", "atomic-container.**"),
                blob_permission("delete", "atomic-container.allowed-object"),
            ],
        )
        .store()
        .await?;
    let partial_blob = agent_key!("BlobStore", "blob-delete-batch-preflight");
    start_card_agent(executor, authority, &partial_blob_component, &partial_blob).await?;
    let denied_delete_batch = executor
        .invoke_and_await_typed::<Result<(), String>>(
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
        .await?;
    assert!(
        denied_delete_batch.is_err(),
        "one denied object must reject the complete blob delete batch"
    );
    for (object, contents) in [("allowed-object", vec![1u8]), ("denied-object", vec![2u8])] {
        assert_eq!(
            executor
                .invoke_and_await_typed::<Result<Vec<u8>, String>>(
                    &partial_blob_component,
                    &partial_blob,
                    "get_data_result",
                    data_value!("atomic-container", object),
                )
                .await?,
            Ok(contents),
            "no object may be deleted when any batch object is denied"
        );
    }
    Ok(())
}

/// Config reads are denied and `get-all` returns no entries without a grant.
async fn assert_protected_config_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let config = agent_key!("WasiConfig", "every-protected-config-import");
    start_card_agent(executor, authority, component, &config).await?;
    let get_denied = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            component,
            &config,
            "get_result",
            data_value!("k1"),
        )
        .await?;
    assert!(get_denied.is_err(), "config get must return a typed denial");
    let get_all = executor
        .invoke_and_await_typed::<Result<Vec<(String, String)>, String>>(
            component,
            &config,
            "get_all_result",
            data_value!(),
        )
        .await?;
    assert_eq!(get_all, Ok(Vec::new()));
    Ok(())
}

/// An admitted secret handle exposes its ID and metadata, but its reveal is denied.
async fn assert_protected_secret_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let secret_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .grant(
            "SecretHandleAgent",
            [config_permission("*"), secret_permission("hold", "*")],
        )
        .store()
        .await?;
    let secret = agent_key!("SecretHandleAgent", "every-protected-secret-import");
    start_card_agent(executor, authority, &secret_component, &secret).await?;
    for method in ["secret_id_result", "secret_metadata_result"] {
        let admitted = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &secret_component,
                &secret,
                method,
                data_value!(),
            )
            .await?;
        assert!(
            admitted.is_ok(),
            "secret {method} must be available after handle admission"
        );
    }
    let reveal_denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &secret_component,
            &secret,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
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
) -> anyhow::Result<(ComponentDto, ParsedAgentKey, OwnedAgentId)> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name(agent_name)
        .without_default_host_permissions("GolemHostApi")
        .grant(
            "GolemHostApi",
            parse_grants(&[
                "agent(?agent) @ * : view : *",
                "oplog(?agent) @ * : read : start=3:end=3",
            ]),
        )
        .store()
        .await?;
    let agent = agent_key!("GolemHostApi", agent_name);
    let (_, worker) = start_card_agent(executor, authority, &component, &agent).await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .grant(
            "GolemHostApi",
            parse_grants(&[
                "oplog(?env/*/*) @ * : read : start=1:end=100",
                "oplog(?env/*/*) @ * : read : start=51:end=150",
            ]),
        )
        .store()
        .await?;
    let agent = agent_key!("GolemHostApi", "oplog-search-window");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let target_agent = agent_key!("GolemHostApi", "oplog-search-target");
    let (_, target) = start_card_agent(&executor, &authority, &component, &target_agent).await?;

    let tip = executor.get_oplog_last_index(&target).await?;
    assert!(tip < 100);
    for index in (tip + 1)..=101 {
        let entry = OplogEntry::Log {
            timestamp: golem_common::model::Timestamp::now_utc(),
            invocation: None,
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
        .invoke_and_await_typed::<Result<Vec<u64>, String>>(
            &component,
            &target_agent,
            "continue_kept_oplog_search",
            data_value!(1u64),
        )
        .await?;
    assert_eq!(
        unopened,
        Err("open_kept_oplog_search must be called first".to_string())
    );
    executor
        .wait_for_status(&target, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    // Use fresh read counters so the old executor's asynchronous status flush (which also
    // reads the oplog to catch up its invocation-result index) cannot count as a search read.
    let executor = executor.restart(Teardown::Shutdown).await?;

    let window = (OplogIndex::INITIAL, 100);
    let reads = executor.oplog_service_reads(&target.agent_id()).len();
    let found = executor
        .invoke_and_await_typed::<Result<Option<Vec<u64>>, String>>(
            &component,
            &agent,
            "search_oplog_result",
            data_value!(target.agent_id(), "windowmarker"),
        )
        .await?
        .map_err(anyhow::Error::msg)?;
    assert_eq!(found, Some(vec![100]));
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id())[reads..],
        [window]
    );

    // Lose the End after scanning an empty window, so the executor must scan again on repair.
    let empty = invoke_losing_end(
        &executor,
        &worker.agent_id(),
        HostFunctionName::GolemApiSearchOplogNext,
        executor.invoke_and_await_typed::<Result<Option<Vec<u64>>, String>>(
            &component,
            &agent,
            "search_oplog_result",
            data_value!(target.agent_id(), "nextmarker"),
        ),
        || {},
    )
    .await?;
    assert_eq!(empty, Ok(Some(vec![])));
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id())[reads..],
        [window; 3]
    );

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let searches = oplog
        .starts_of("golem::api::search-oplog::get-next")
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        searches.len(),
        2,
        "repair must reuse the second search's Start"
    );
    assert_eq!(oplog.call(searches[1]).ends.len(), 1);

    let executor = executor.restart(Teardown::Shutdown).await?;
    let denied = executor
        .invoke_and_await_typed::<Result<Vec<u64>, String>>(
            &component,
            &agent,
            "continue_kept_oplog_search",
            data_value!(1u64),
        )
        .await?;
    assert_eq!(denied, Err("OplogReadError::PermissionDenied".to_string()));
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id()),
        Vec::<(OplogIndex, u64)>::new()
    );

    let new_search = executor
        .invoke_and_await_typed::<Result<Option<Vec<u64>>, String>>(
            &component,
            &agent,
            "search_oplog_result",
            data_value!(target.agent_id(), "windowmarker"),
        )
        .await?;
    assert_eq!(new_search, Ok(Some(vec![100])));
    assert_eq!(executor.oplog_service_reads(&target.agent_id()), [window]);

    let read = executor
        .invoke_and_await_typed::<Result<Option<u64>, String>>(
            &component,
            &agent,
            "read_oplog_batch_size",
            data_value!(target.agent_id(), 1u64),
        )
        .await?;
    assert_eq!(read, Ok(Some(100)));
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id()),
        [window, window]
    );

    // The oplog starts at index 1, so a read from 0 reads the same window as a read from 1, and
    // the grant check of its batch covers exactly that window.
    let from_zero = executor
        .invoke_and_await_typed::<Result<Option<u64>, String>>(
            &component,
            &agent,
            "read_oplog_batch_size",
            data_value!(target.agent_id(), 0u64),
        )
        .await?;
    assert_eq!(from_zero, Ok(Some(100)));
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id()),
        [window; 3]
    );

    // A read from a later index takes the component revision at its start from the status of
    // the agent, so it reads no entry before its start.
    let tip = executor.get_oplog_last_index(&target).await?;
    let reads = executor.oplog_service_reads(&target.agent_id()).len();
    let later = executor
        .invoke_and_await_typed::<Result<Option<u64>, String>>(
            &component,
            &agent,
            "read_oplog_batch_size",
            data_value!(target.agent_id(), 51u64),
        )
        .await?;
    assert_eq!(
        executor.oplog_service_reads(&target.agent_id())[reads..],
        [(OplogIndex::from_u64(51), tip - 50)]
    );
    assert_eq!(later, Ok(Some(tip - 50)));
    Ok(())
}

/// A guest batch that starts after index 1 decodes its first entries with the component revision
/// of the last successful update before its start. The target runs `set`, which only the second
/// revision has, between an update to that revision and an update away from it, so only that
/// revision decodes the output of `set`. The input of an agent method invocation does not show the
/// revision, because the public entry gives the original input without the component metadata.
/// A revert then deletes both updates and `set`. The status no longer holds the first update, so a
/// batch that starts after it starts with the revision of `Create`, but it still decodes the output
/// of `set` with the revision that the `AgentInvocationFinished` entry recorded.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_later_guest_oplog_batch_decodes_with_the_revision_at_its_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;

    let updated = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let target_agent = agent_key!("UpdateTest");
    configure_scope_card_root(&authority, &updated, &target_agent)?;
    let target = executor
        .start_agent(&updated.id, target_agent.clone())
        .await?;
    let wait_for_successful_updates = async |count: usize| {
        executor
            .wait_for_update_counts(&target, UpdateCounts::new(0, count, 0), SETTLE_TIMEOUT)
            .await
    };

    let with_set = executor
        .update_component(&updated.id, "it_agent_update_v3_release")
        .await?;
    executor
        .manual_update_worker(&target, with_set.revision, false)
        .await?;
    wait_for_successful_updates(1).await?;
    let set = executor
        .invoke_and_await_typed::<u64>(&updated, &target_agent, "set", data_value!(7u64))
        .await?;
    assert_eq!(set, 7);
    let without_set = executor
        .update_component(&updated.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&target, without_set.revision, false)
        .await?;
    wait_for_successful_updates(2).await?;

    let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let updates = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 2);
    let start = updates[0].next();

    let reader = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .grant(
            "GolemHostApi",
            parse_grants(&["oplog(?env/*/*) @ * : read : *"]),
        )
        .store()
        .await?;
    let reader_agent = agent_key!("GolemHostApi", "later-oplog-batch-reader");
    // The target keeps its card as the reader's card becomes the root card.
    authority.add_card(
        authority
            .root_card()
            .expect("the target card is the root card"),
    );
    configure_scope_card_root(&authority, &reader, &reader_agent)?;
    executor
        .start_agent(&reader.id, reader_agent.clone())
        .await?;
    let outputs = executor
        .invoke_and_await_typed::<Result<Vec<(String, Vec<u64>)>, String>>(
            &reader,
            &reader_agent,
            "read_oplog_method_outputs",
            data_value!(target.agent_id(), start.as_u64()),
        )
        .await?;
    assert_eq!(outputs, Ok(vec![("set".to_string(), vec![7])]));

    let first_pending_update = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .map(|entry| entry.oplog_index)
        .expect("the first update is pending before it succeeds");
    executor
        .revert(
            &target,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: first_pending_update.previous(),
            }),
        )
        .await?;
    let outputs_after_revert = executor
        .invoke_and_await_typed::<Result<Vec<(String, Vec<u64>)>, String>>(
            &reader,
            &reader_agent,
            "read_oplog_method_outputs",
            data_value!(target.agent_id(), start.as_u64()),
        )
        .await?;
    assert_eq!(
        outputs_after_revert,
        Ok(vec![("set".to_string(), vec![7])]),
        "a batch that starts in the region the revert deleted decodes the output of `set` with \
         the revision that recorded it"
    );
    Ok(())
}

/// A `FailedUpdate` in a guest oplog batch shows the expected request of its divergence, which the
/// recorded `Start` at the divergence index holds. When that index lies outside the batch, the
/// batch also needs the grant for it, as `enrich-oplog-entries` does: without the grant the batch
/// is refused and the `Start` is not read, and with it the batch gives the request of the `Start`.
/// The target holds a failed update at 100, which the first search batch (1 to 100) holds, and
/// one at 250, which a `get-oplog` batch from 201 holds; both name the `Start` at 150.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_guest_oplog_batch_needs_the_grant_for_a_divergence_index_outside_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::{
        DurableFunctionType, HostRequestMonotonicClockDuration, OplogPayload, ReplayDivergence,
        ReplayHostCall, ReplayStep, UpdateFailureClass,
    };

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_agent = agent_key!("GolemHostApi", "divergence-grant-target");
    configure_scope_card_root(&authority, &target_component, &target_agent)?;
    let target = executor
        .start_agent(&target_component.id, target_agent.clone())
        .await?;

    let divergence_index = OplogIndex::from_u64(150);
    let function_name = HostFunctionName::Custom("divergent-call".to_string());
    let tip = executor.get_oplog_last_index(&target).await?;
    assert!(tip < 99);
    for index in (tip + 1)..=260 {
        let entry = match index {
            100 | 250 => OplogEntry::FailedUpdate {
                timestamp: golem_common::model::Timestamp::now_utc(),
                target_revision: target_component.revision,
                details: None,
                snapshot_assisted_details: None,
                update_attempt_index: None,
                snapshot_fault: None,
                failure_class: UpdateFailureClass::Divergence,
                divergence: Some(Box::new(ReplayDivergence {
                    oplog_index: divergence_index,
                    expected: ReplayStep::HostCall(ReplayHostCall {
                        function_name: function_name.to_string(),
                        durable_function_type: DurableFunctionType::ReadLocal.into(),
                        parent_start_index: None,
                        invocation_id: None,
                        observational_owner: None,
                        carries_request: true,
                        request: None,
                    }),
                    actual: ReplayStep::EndOfHistory(golem_schema::Empty {}),
                    mismatched: vec![],
                    replay_start: None,
                })),
            },
            150 => OplogEntry::Start {
                timestamp: golem_common::model::Timestamp::now_utc(),
                parent_start_index: None,
                function_name: function_name.clone(),
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(
                    HostRequestMonotonicClockDuration {
                        duration_in_nanos: 4242,
                    }
                    .into(),
                ))),
                durable_function_type: DurableFunctionType::ReadLocal,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
            _ => OplogEntry::Log {
                timestamp: golem_common::model::Timestamp::now_utc(),
                parent_start_index: None,
                level: golem_common::model::oplog::LogLevel::Stderr,
                context: String::new(),
                message: "filler".to_string(),
                trace_context: None,
                invocation: None,
            },
        };
        let added = executor
            .add_and_commit_oplog_entry(&target.agent_id(), entry)
            .await?;
        assert_eq!(added.as_u64(), index);
    }

    let mut results = Vec::new();
    for (name, grants) in [
        (
            "divergence-ungranted",
            &[
                "oplog(?env/*/*) @ * : read : start=1:end=100",
                "oplog(?env/*/*) @ * : read : start=201:end=300",
            ][..],
        ),
        (
            "divergence-granted",
            &[
                "oplog(?env/*/*) @ * : read : start=1:end=100",
                "oplog(?env/*/*) @ * : read : start=201:end=300",
                "oplog(?env/*/*) @ * : read : start=150:end=150",
            ][..],
        ),
    ] {
        let reader = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant("GolemHostApi", parse_grants(grants))
            .store()
            .await?;
        let reader_agent = agent_key!("GolemHostApi", name);
        // The target keeps its card as the reader's card becomes the root card.
        authority.add_card(
            authority
                .root_card()
                .expect("the previous card is the root card"),
        );
        configure_scope_card_root(&authority, &reader, &reader_agent)?;
        executor
            .start_agent(&reader.id, reader_agent.clone())
            .await?;

        let reads = executor.oplog_service_reads(&target.agent_id()).len();
        let search = executor
            .invoke_and_await_typed::<Result<Option<Vec<(u64, Option<Vec<u64>>)>>, String>>(
                &reader,
                &reader_agent,
                "search_oplog_divergence_requests",
                data_value!(target.agent_id(), "failed-update"),
            )
            .await?;
        let search_read_the_start = executor.oplog_service_reads(&target.agent_id())[reads..]
            .contains(&(divergence_index, 1));

        let reads = executor.oplog_service_reads(&target.agent_id()).len();
        let batch = executor
            .invoke_and_await_typed::<Result<Option<(u64, Vec<Option<Vec<u64>>>)>, String>>(
                &reader,
                &reader_agent,
                "read_oplog_divergence_requests",
                data_value!(target.agent_id(), 201u64),
            )
            .await?;
        let batch_read_the_start = executor.oplog_service_reads(&target.agent_id())[reads..]
            .contains(&(divergence_index, 1));
        results.push((
            name,
            search,
            search_read_the_start,
            batch,
            batch_read_the_start,
        ));
    }

    let denied = "OplogReadError::PermissionDenied".to_string();
    let last = executor.get_oplog_last_index(&target).await?;
    assert_eq!(
        results,
        vec![
            (
                "divergence-ungranted",
                Err(denied.clone()),
                false,
                Err(denied),
                false
            ),
            (
                "divergence-granted",
                Ok(Some(vec![(100, Some(vec![4242]))])),
                true,
                Ok(Some(((last - 200).min(100), vec![Some(vec![4242])]))),
                true
            ),
        ]
    );
    Ok(())
}

/// The attribution of an entry in a guest oplog batch reads the `Start` entries that own the
/// entry. When an owner lies outside the batch, the batch also needs the grant for it: without the
/// grant the batch is refused and the owner is not read, and with it the batch reads the owner and
/// attributes the entry. The target holds a log entry at 250, which a `get-oplog` batch from 201
/// holds, owned by the custom `Start` at 150, which the agent itself executed.
///
/// A guest search has no case here. It starts at index 1 and reads its batches one after the
/// other, and each batch needs the grant for its whole window. With a grant that does not change,
/// an owner before a later batch lies in an earlier batch, which the grant already covered, so the
/// check of the search can refuse an owner only when the grant gets narrower between two batches.
/// The unit test `entity_attribution_is_nested_page_independent_and_order_preserving` covers the
/// check of the search.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_guest_oplog_batch_needs_the_grant_for_an_owner_start_outside_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::{DurableFunctionType, LogLevel};

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_agent = agent_key!("GolemHostApi", "owner-grant-target");
    configure_scope_card_root(&authority, &target_component, &target_agent)?;
    let target = executor
        .start_agent(&target_component.id, target_agent.clone())
        .await?;

    let owner_index = OplogIndex::from_u64(150);
    let tip = executor.get_oplog_last_index(&target).await?;
    assert!(tip < 99);
    for index in (tip + 1)..=260 {
        let entry = match index {
            150 => OplogEntry::Start {
                timestamp: golem_common::model::Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::Custom("owner-call".to_string()),
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::WriteLocal,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
            _ => OplogEntry::Log {
                timestamp: golem_common::model::Timestamp::now_utc(),
                parent_start_index: (index == 250).then_some(owner_index),
                level: LogLevel::Stderr,
                context: String::new(),
                message: match index {
                    250 => "owned-entry",
                    _ => "filler",
                }
                .to_string(),
                trace_context: None,
                invocation: None,
            },
        };
        let added = executor
            .add_and_commit_oplog_entry(&target.agent_id(), entry)
            .await?;
        assert_eq!(added.as_u64(), index);
    }

    let mut results = Vec::new();
    for (name, grants) in [
        (
            "owner-ungranted",
            &[
                "oplog(?env/*/*) @ * : read : start=1:end=100",
                "oplog(?env/*/*) @ * : read : start=201:end=300",
            ][..],
        ),
        (
            "owner-granted",
            &[
                "oplog(?env/*/*) @ * : read : start=1:end=100",
                "oplog(?env/*/*) @ * : read : start=201:end=300",
                "oplog(?env/*/*) @ * : read : start=150:end=150",
            ][..],
        ),
    ] {
        let reader = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant("GolemHostApi", parse_grants(grants))
            .store()
            .await?;
        let reader_agent = agent_key!("GolemHostApi", name);
        // The target keeps its card as the reader's card becomes the root card.
        authority.add_card(
            authority
                .root_card()
                .expect("the previous card is the root card"),
        );
        configure_scope_card_root(&authority, &reader, &reader_agent)?;
        executor
            .start_agent(&reader.id, reader_agent.clone())
            .await?;

        let reads = executor.oplog_service_reads(&target.agent_id()).len();
        let batch = executor
            .invoke_and_await_typed::<Result<Option<u64>, String>>(
                &reader,
                &reader_agent,
                "read_oplog_batch_size",
                data_value!(target.agent_id(), 201u64),
            )
            .await?;
        let batch_read_the_owner =
            executor.oplog_service_reads(&target.agent_id())[reads..].contains(&(owner_index, 1));
        results.push((name, batch, batch_read_the_owner));
    }

    let denied = "OplogReadError::PermissionDenied".to_string();
    let last = executor.get_oplog_last_index(&target).await?;
    assert_eq!(
        results,
        vec![
            ("owner-ungranted", Err(denied), false),
            ("owner-granted", Ok(Some((last - 200).min(100))), true),
        ]
    );
    Ok(())
}

/// Whether one of `reads`, the `(start, count)` ranges that the oplog service read, holds `index`.
fn reads_index(reads: &[(OplogIndex, u64)], index: OplogIndex) -> bool {
    reads.iter().any(|(start, count)| {
        (start.as_u64()..start.as_u64().saturating_add(*count)).contains(&index.as_u64())
    })
}

/// The public form of an entry can read the entry that holds its result: the `Start` and the
/// `RemoteResult` session record of an RPC `End`, and the `AgentInvocationReturned` of an
/// `AgentInvocationFinished`. A `get-oplog` batch from 201 holds such an `End` at 250, whose
/// `Start` is at 140 and whose session record is at 150, and such an `AgentInvocationFinished` at
/// 260, whose returned value is at 170. The batch reads each of these entries outside it only with
/// a grant for its index. A reader without the grant for one of them is refused, and the batch
/// does not read that entry. A reader with the grant for all of them gets the batch.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_guest_oplog_batch_needs_the_grant_for_a_referred_result_outside_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::{
        DURABLE_STREAM_FORMAT_VERSION, StreamRegistrationInvocation, StreamSessionRecord,
        StreamSessionRemoteResultRecord,
    };
    use golem_common::model::oplog::payload::types::{RecordedRpcResult, RemoteResultReference};
    use golem_common::model::oplog::{
        DurableFunctionType, FinishedResult, HostResponseGolemRpcInvokeAndAwait, LogLevel,
        OplogPayload, ReturnedValue,
    };
    use prost::Message;

    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_agent = agent_key!("GolemHostApi", "referred-result-target");
    configure_scope_card_root(&authority, &target_component, &target_agent)?;
    let target = executor
        .start_agent(&target_component.id, target_agent.clone())
        .await?;

    let (rpc_start, session, returned) = (
        OplogIndex::from_u64(140),
        OplogIndex::from_u64(150),
        OplogIndex::from_u64(170),
    );
    let value = golem_common::schema::streaming::encode_recursive_stream_value(
        &SchemaValue::String("the referred result".into()),
        |_, _| Ok(0),
    )
    .map_err(|error| anyhow::anyhow!(error))?
    .encode_to_vec();
    let session_key = StreamRegistrationInvocation::Local(uuid::Uuid::new_v4().into());
    let invocation_id = uuid::Uuid::new_v4().into();
    let tip = executor.get_oplog_last_index(&target).await?;
    assert!(tip < 99);
    for index in (tip + 1)..=260 {
        let timestamp = golem_common::model::Timestamp::now_utc();
        let entry = match index {
            140 => OplogEntry::Start {
                timestamp,
                parent_start_index: None,
                function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
            150 => OplogEntry::StreamSession {
                timestamp,
                entity_parent_start_index: None,
                record: OplogPayload::Inline(Box::new(StreamSessionRecord::RemoteResult(
                    StreamSessionRemoteResultRecord {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: session_key.clone(),
                        result: value.clone(),
                        stream_mappings: vec![],
                    },
                ))),
                summary: None,
                tool_contract: None,
            },
            170 => OplogEntry::AgentInvocationReturned {
                timestamp,
                invocation_id,
                result: OplogPayload::Inline(Box::new(ReturnedValue {
                    value: value.clone(),
                    stream_bindings: vec![],
                })),
                method_name: None,
                component_revision: target_component.revision,
            },
            250 => OplogEntry::end(
                rpc_start,
                Some(OplogPayload::Inline(Box::new(HostResponse::from(
                    HostResponseGolemRpcInvokeAndAwait {
                        result: RecordedRpcResult::Remote(RemoteResultReference {
                            index: session,
                            session_key: session_key.clone(),
                        }),
                    },
                )))),
                false,
                None,
                None,
                None,
            ),
            260 => OplogEntry::AgentInvocationFinished {
                timestamp,
                invocation_id,
                result: FinishedResult::Returned(returned),
                method_name: None,
                consumed_fuel: 0,
                component_revision: target_component.revision,
                awaits_settlement: false,
                tool_contract: None,
            },
            _ => OplogEntry::Log {
                timestamp,
                parent_start_index: None,
                invocation: None,
                level: LogLevel::Stderr,
                context: String::new(),
                message: "filler".to_string(),
                trace_context: None,
            },
        };
        let added = executor
            .add_and_commit_oplog_entry(&target.agent_id(), entry)
            .await?;
        assert_eq!(added.as_u64(), index);
    }
    // The stop writes the status of the target now. A later background write would read the oplog
    // of the target during a batch of the test.
    executor.stop_when_idle(&target, GATE_TIMEOUT).await?;

    let referred = [rpc_start, session, returned];
    let mut results = Vec::new();
    for (name, ungranted) in [
        ("rpc-start-ungranted", Some(rpc_start)),
        ("session-ungranted", Some(session)),
        ("returned-ungranted", Some(returned)),
        ("referred-granted", None),
    ] {
        let grants = std::iter::once("oplog(?env/*/*) @ * : read : start=201:end=300".to_string())
            .chain(
                referred
                    .iter()
                    .filter(|index| Some(**index) != ungranted)
                    .map(|index| format!("oplog(?env/*/*) @ * : read : start={index}:end={index}")),
            )
            .collect::<Vec<_>>();
        let reader = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant(
                "GolemHostApi",
                parse_grants(&grants.iter().map(String::as_str).collect::<Vec<_>>()),
            )
            .store()
            .await?;
        let reader_agent = agent_key!("GolemHostApi", name);
        // The target keeps its card as the reader's card becomes the root card.
        authority.add_card(
            authority
                .root_card()
                .expect("the previous card is the root card"),
        );
        configure_scope_card_root(&authority, &reader, &reader_agent)?;
        executor
            .start_agent(&reader.id, reader_agent.clone())
            .await?;

        let reads = executor.oplog_service_reads(&target.agent_id()).len();
        let batch = executor
            .invoke_and_await_typed::<Result<Option<u64>, String>>(
                &reader,
                &reader_agent,
                "read_oplog_batch_size",
                data_value!(target.agent_id(), 201u64),
            )
            .await?;
        let read = executor.oplog_service_reads(&target.agent_id())[reads..].to_vec();
        let read_referred = referred
            .iter()
            .filter(|index| reads_index(&read, **index))
            .copied()
            .collect::<Vec<_>>();
        results.push((name, batch, read_referred));
    }

    let denied = "OplogReadError::PermissionDenied".to_string();
    let last = executor.get_oplog_last_index(&target).await?;
    assert_eq!(
        results,
        vec![
            ("rpc-start-ungranted", Err(denied.clone()), vec![]),
            ("session-ungranted", Err(denied.clone()), vec![rpc_start]),
            ("returned-ungranted", Err(denied), vec![rpc_start, session]),
            (
                "referred-granted",
                Ok(Some((last - 200).min(100))),
                referred.to_vec()
            ),
        ]
    );
    Ok(())
}

/// `enrich-oplog-entries` reads the `AgentInvocationReturned` that a raw `AgentInvocationFinished`
/// refers to, also when the guest does not pass it. A grant for the index of the passed entry
/// alone refuses a result outside it, and the call does not read that result.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn oplog_enrichment_requires_the_grant_for_a_referred_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reader = TargetOplogReader::start(
        deps,
        last_unique_id,
        host_api_tests,
        "referred-result",
        false,
    )
    .await?;
    let returned = OplogIndex::from_u64(2);

    let (enriched, reads) = reader
        .invoke(
            "enrich_forged_finished_result",
            data_value!(reader.target.agent_id(), reader.granted, returned.as_u64()),
        )
        .await?;
    assert_eq!(
        enriched,
        Err("agent operation permission denied".to_string())
    );
    assert!(
        !reads_index(&reads, returned),
        "the call reads no entry outside its grant: {reads:?}"
    );
    Ok(())
}

/// `enrich-oplog-entries` reads the `ToolResultContract` that a raw entry with a tool result names.
/// The guest chooses the index, so the grant of the reader must cover it. A reader whose grant
/// covers only the index of the passed entry is refused, and the call does not read the contract.
/// A reader whose grant also covers the contract gets the entry.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn oplog_enrichment_requires_the_grant_for_a_named_tool_contract(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let forged = ForgedRpcEnd::start(
        deps,
        last_unique_id,
        host_api_tests,
        "named-contract",
        |overrides| overrides,
    )
    .await?;
    let target = forged.target.agent_id();
    let entry = (ForgedRpcEnd::END, ForgedRpcEnd::END);
    let contract = (ForgedRpcEnd::CONTRACT, ForgedRpcEnd::CONTRACT);
    let result = golem_common::serialization::serialize(&RecordedInvocationResult::ExternalTool(
        Ok(Some(SchemaValue::String("forged".to_string()))),
    ))
    .map_err(anyhow::Error::msg)?;

    let mut results = Vec::new();
    for (name, windows) in [
        ("contract-ungranted", vec![entry]),
        ("contract-granted", vec![entry, contract]),
    ] {
        let reader = forged.reader(host_api_tests, name, &windows).await?;
        let reads = forged.executor.oplog_service_reads(&target).len();
        let enriched = forged
            .executor
            .invoke_and_await_typed::<Result<(), String>>(
                &reader.component,
                &reader.agent,
                "enrich_forged_finished_contract",
                data_value!(
                    target.clone(),
                    ForgedRpcEnd::END.as_u64(),
                    ForgedRpcEnd::CONTRACT.as_u64(),
                    result.clone()
                ),
            )
            .await?;
        let reads = forged.executor.oplog_service_reads(&target)[reads..].to_vec();
        results.push((name, enriched, reads_index(&reads, ForgedRpcEnd::CONTRACT)));
    }

    assert_eq!(
        results,
        vec![
            (
                "contract-ungranted",
                Err("agent operation permission denied".to_string()),
                false
            ),
            ("contract-granted", Ok(()), true),
        ],
        "the call reads the contract only with a grant for it"
    );
    Ok(())
}

/// The agent runs the entries of a region that a revert later drops with the revision of the
/// update in the region, and the entries after the revert with the revision that the revert
/// restores. The target starts on the revision without `set`. It is updated to the revision with
/// `set`, runs `set(7)`, and is reverted to the entry before the update. It is updated to the
/// revision with `set` again, then to a revision without `set`, and is reverted to the entry
/// before the second update; then it runs `set(9)`. Only the revision with `set` decodes the output
/// of either call. Every public oplog read, guest and remote, from index 1 and from the first
/// dropped entry of each revert, decodes both outputs.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn oplog_reads_decode_the_entries_around_a_revert_with_the_revision_that_the_agent_ran_them_with(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let target_agent = agent_key!("UpdateTest");
    configure_scope_card_root(&authority, &component, &target_agent)?;
    let target = executor
        .start_agent(&component.id, target_agent.clone())
        .await?;
    let without_set = component.revision;
    let with_set = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?
        .revision;
    let without_set_again = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?
        .revision;

    let update_to = async |revision| {
        executor
            .manual_update_worker(&target, revision, false)
            .await?;
        executor
            .wait_for_metadata(
                &target,
                SETTLE_TIMEOUT,
                format!("the target to run revision {revision} with no pending update"),
                |metadata| {
                    metadata.component_revision == revision
                        && UpdateCounts::of(metadata).pending == 0
                },
            )
            .await
    };
    let revert_to = async |last_oplog_index: OplogIndex| {
        executor
            .revert(
                &target,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex { last_oplog_index }),
            )
            .await?;
        anyhow::Ok(
            executor
                .get_worker_metadata(&target)
                .await?
                .component_revision,
        )
    };
    let set = async |value: u64| {
        executor
            .invoke_and_await_typed::<u64>(&component, &target_agent, "set", data_value!(value))
            .await
    };

    let before_first_update = OplogIndex::from_u64(executor.get_oplog_last_index(&target).await?);
    update_to(with_set).await?;
    assert_eq!(set(7).await?, 7);
    let after_first_revert = revert_to(before_first_update).await?;
    update_to(with_set).await?;
    let before_second_update = OplogIndex::from_u64(executor.get_oplog_last_index(&target).await?);
    update_to(without_set_again).await?;
    let after_second_revert = revert_to(before_second_update).await?;
    assert_eq!(set(9).await?, 9);
    assert_eq!(
        (after_first_revert, after_second_revert),
        (without_set, with_set)
    );

    let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let restored_revisions = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Revert(revert) => Some(revert.restored_revision),
            _ => None,
        })
        .collect::<Vec<_>>();
    let starts = [
        OplogIndex::INITIAL,
        before_first_update.next(),
        before_second_update.next(),
    ];

    let mut remote = Vec::new();
    for from in starts {
        let outputs = executor
            .get_oplog(&target, from)
            .await?
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some("set") =>
                {
                    match finished.result {
                        PublicAgentInvocationResult::AgentMethod(output) => {
                            Some(output.output.into_parts().1)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        remote.push((from, outputs));
    }

    let reader = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .grant(
            "GolemHostApi",
            parse_grants(&["oplog(?env/*/*) @ * : read : *"]),
        )
        .store()
        .await?;
    let reader_agent = agent_key!("GolemHostApi", "reverted-oplog-reader");
    // The target keeps its card as the reader's card becomes the root card.
    authority.add_card(
        authority
            .root_card()
            .expect("the target card is the root card"),
    );
    configure_scope_card_root(&authority, &reader, &reader_agent)?;
    executor
        .start_agent(&reader.id, reader_agent.clone())
        .await?;
    let mut guest = Vec::new();
    for from in starts {
        let outputs = executor
            .invoke_and_await_typed::<Result<Vec<(String, Vec<u64>)>, String>>(
                &reader,
                &reader_agent,
                "read_oplog_method_outputs",
                data_value!(target.agent_id(), from.as_u64()),
            )
            .await?;
        guest.push((from, outputs));
    }

    let output = SchemaValue::U64;
    let call = |value: u64| ("set".to_string(), vec![value]);
    assert_eq!(
        (restored_revisions, remote, guest),
        (
            vec![without_set, with_set],
            vec![
                (starts[0], vec![output(7), output(9)]),
                (starts[1], vec![output(7), output(9)]),
                (starts[2], vec![output(9)]),
            ],
            vec![
                (starts[0], Ok(vec![call(7), call(9)])),
                (starts[1], Ok(vec![call(7), call(9)])),
                (starts[2], Ok(vec![call(9)])),
            ],
        )
    );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                "enrich_forged_failed_update_result",
                data_value!(3u64, divergence_index),
            )
            .await?;
        assert_eq!(
            enriched.is_ok(),
            granted,
            "divergence index {divergence_index:?}: {enriched:?}"
        );
    }
    Ok(())
}

/// A target agent, and a reader agent whose grant covers only the last index of the oplog of the
/// target. With `expire`, the oplog of the target starts at that index, and the executor runs on
/// storage that keeps the retained start of the target. The reader reads the oplog of another
/// agent, so the reads of the oplog of the target are the reads of the reader.
struct TargetOplogReader {
    executor: TestWorkerExecutor,
    target: OwnedAgentId,
    /// The index of the oplog of the target that the grant of the reader covers.
    granted: u64,
    reader: ComponentDto,
    reader_agent: ParsedAgentKey,
    reader_id: OwnedAgentId,
}

impl TargetOplogReader {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        name: &str,
        expire: bool,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let ScopeCardTest {
            authority,
            executor,
            ..
        } = ScopeCardTest::start_with(deps, context.clone(), |overrides| {
            overrides.with_agent_sockets()
        })
        .await?;
        let target_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target_agent = agent_key!("GolemHostApi", format!("{name}-target"));
        configure_scope_card_root(&authority, &target_component, &target_agent)?;
        let target = executor
            .start_agent(&target_component.id, target_agent)
            .await?;
        let granted = executor.get_oplog_last_index(&target).await?;
        assert!(granted > 2);
        // The stop writes the status of the target now. A later background write would read the
        // oplog of the target and look up its retention during a call of the test.
        executor.stop_when_idle(&target, GATE_TIMEOUT).await?;
        let (authority, executor) = if expire {
            executor.release().await?;
            force_oplog_retained_start(deps, &context, &target, OplogIndex::from_u64(granted))
                .await?;
            let ScopeCardTest {
                authority,
                executor,
                ..
            } = ScopeCardTest::start_with(deps, context.clone(), |overrides| {
                overrides.with_agent_sockets()
            })
            .await?;
            (authority, executor)
        } else {
            (authority, executor)
        };
        let reader = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .name(&format!("{name}-reader"))
            .without_default_host_permissions("GolemHostApi")
            .grant(
                "GolemHostApi",
                parse_grants(&[
                    "agent(?agent) @ * : view : *",
                    &format!("oplog(?env/*/*) @ * : read : start={granted}:end={granted}"),
                ]),
            )
            .store()
            .await?;
        let reader_agent = agent_key!("GolemHostApi", format!("{name}-reader"));
        let (_, reader_id) =
            start_card_agent(&executor, &authority, &reader, &reader_agent).await?;
        Ok(Self {
            executor,
            target,
            granted,
            reader,
            reader_agent,
            reader_id,
        })
    }

    /// Invokes `method` of the reader with `parameters`, and returns its result with the reads of
    /// the oplog of the target that the invocation started.
    async fn invoke(
        &self,
        method: &str,
        parameters: TypedSchemaValue,
    ) -> anyhow::Result<(Result<(), String>, Vec<(OplogIndex, u64)>)> {
        let reads = self
            .executor
            .oplog_service_reads(&self.target.agent_id)
            .len();
        let result = self
            .executor
            .invoke_and_await_typed::<Result<(), String>>(
                &self.reader,
                &self.reader_agent,
                method,
                parameters,
            )
            .await?;
        let reads = self.executor.oplog_service_reads(&self.target.agent_id)[reads..].to_vec();
        Ok((result, reads))
    }
}

/// `enrich-oplog-entries` does not read the recorded `Start` at a divergence index below the
/// retained start of the oplog, so the grant need not cover that index. The oplog of the target
/// starts at its last index. A forged failed update at that index, whose divergence names the
/// index before it, enriches with a grant for the index of the failed update alone, and the call
/// does not read the index of the divergence. A divergence at or after the retained start still
/// needs the grant.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn oplog_enrichment_needs_no_grant_for_a_divergence_below_the_retained_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reader = TargetOplogReader::start(
        deps,
        last_unique_id,
        host_api_tests,
        "expired-divergence",
        true,
    )
    .await?;
    let retained_start = reader.granted;

    let mut results = Vec::new();
    for divergence_index in [retained_start - 1, retained_start + 1] {
        let (result, reads) = reader
            .invoke(
                "enrich_forged_failed_update_of",
                data_value!(reader.target.agent_id(), retained_start, divergence_index),
            )
            .await?;
        let read_divergence = reads_index(&reads, OplogIndex::from_u64(divergence_index));
        results.push((result, read_divergence));
    }
    assert_eq!(
        results,
        vec![
            (Ok(()), false),
            (Err("agent operation permission denied".to_string()), false),
        ]
    );
    Ok(())
}

/// `enrich-oplog-entries` neither checks the grant for nor reads an `AgentInvocationReturned`
/// below the retained start of the oplog that a forged `AgentInvocationFinished` refers to, also
/// at index 1, which the oplog lets a reader read alone. The call fails as expired, not as
/// refused, although the grant does not cover that index.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn oplog_enrichment_reads_no_referred_result_below_the_retained_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reader =
        TargetOplogReader::start(deps, last_unique_id, host_api_tests, "expired-result", true)
            .await?;
    let retained_start = reader.granted;

    for returned_index in [1, retained_start - 1] {
        let (result, reads) = reader
            .invoke(
                "enrich_forged_finished_result",
                data_value!(reader.target.agent_id(), retained_start, returned_index),
            )
            .await?;
        let error = result.expect_err("the referred result is expired");
        assert!(
            error.contains(&format!("expired: it starts at index {retained_start}")),
            "returned index {returned_index}: {error}"
        );
        assert!(
            !reads_index(&reads, OplogIndex::from_u64(returned_index)),
            "returned index {returned_index}: the call reads no expired entry: {reads:?}"
        );
    }
    Ok(())
}

/// A retention whose retained start is at `granted`.
fn retention_at(granted: u64) -> OplogRetention {
    OplogRetention::at_boundary(OplogIndex::from_u64(granted), ComponentRevision::INITIAL)
}

/// `enrich-oplog-entries` reads the expected request of a divergence only when the retention that
/// its grant check read keeps the index. The grant check reads a retained start at the index of a
/// forged failed update, so it does not name the divergence before it, and the grant covers only
/// the failed update. The retention lookups after the grant check give the whole oplog, which
/// holds the divergence. The call enriches the entry and does not read the divergence.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn oplog_enrichment_reads_no_divergence_that_its_grant_check_omitted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reader = TargetOplogReader::start(
        deps,
        last_unique_id,
        host_api_tests,
        "omitted-divergence",
        false,
    )
    .await?;
    let divergence = reader.granted - 1;

    reader
        .executor
        .answer_next_oplog_retention(&reader.target.agent_id, retention_at(reader.granted));
    let (enriched, reads) = reader
        .invoke(
            "enrich_forged_failed_update_of",
            data_value!(reader.target.agent_id(), reader.granted, divergence),
        )
        .await?;
    assert_eq!(enriched, Ok(()), "the grant check omits the divergence");
    assert!(
        !reads_index(&reads, OplogIndex::from_u64(divergence)),
        "the call reads no divergence that its grant check omitted: {reads:?}"
    );
    Ok(())
}

/// The repair of an incomplete `enrich-oplog-entries` call checks the grant again, and reads the
/// expected request of a divergence only when the retention that this check read keeps the index,
/// as the live call does. Both grant checks read a retained start at the index of the forged
/// failed update, and every later retention lookup gives the whole oplog.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn an_oplog_enrichment_repair_reads_no_divergence_that_its_grant_check_omitted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reader = TargetOplogReader::start(
        deps,
        last_unique_id,
        host_api_tests,
        "omitted-divergence-repair",
        false,
    )
    .await?;
    let executor = &reader.executor;
    let target = &reader.target.agent_id;
    let divergence = reader.granted - 1;

    let reads = executor.oplog_service_reads(target).len();
    executor.answer_next_oplog_retention(target, retention_at(reader.granted));
    // Lose the End of the live call, so that the retry repairs it from its Start alone.
    let enriched = invoke_losing_end(
        executor,
        &reader.reader_id.agent_id,
        HostFunctionName::GolemApiEnrichOplogEntries,
        executor.invoke_and_await_typed::<Result<(), String>>(
            &reader.reader,
            &reader.reader_agent,
            "enrich_forged_failed_update_of",
            data_value!(reader.target.agent_id(), reader.granted, divergence),
        ),
        || executor.answer_next_oplog_retention(target, retention_at(reader.granted)),
    )
    .await?;
    let reads = executor.oplog_service_reads(target)[reads..].to_vec();
    assert_eq!(enriched, Ok(()), "the repair of a granted read must enrich");
    assert!(
        !reads_index(&reads, OplogIndex::from_u64(divergence)),
        "neither the call nor its repair reads a divergence that its grant check omitted: \
         {reads:?}"
    );
    Ok(())
}

/// A target agent whose oplog holds the `Start` of an RPC at 60, its `RemoteResult` session record
/// at 70, a `ToolResultContract` at 80, a forged RPC `End` at 120 whose response refers to that
/// session record, and a `FailedUpdate` at 125 whose divergence names the `Start`. Its readers read
/// the `End` with `get-oplog` or `search-oplog`, or pass it to `enrich-oplog-entries`. The public
/// form of the `End` reads the `Start` and the session record, which are outside a batch from the
/// `End` and outside the search window of the `End`. A batch from the `End` and that search window
/// also hold the `FailedUpdate`, whose details match a search for `End` entries, so their reads
/// check the grant for the divergence index.
struct ForgedRpcEnd {
    context: TestContext,
    authority: Arc<ScopeCardAuthority>,
    executor: TestWorkerExecutor,
    target: OwnedAgentId,
    response: Vec<u8>,
}

/// A reader agent of a [`ForgedRpcEnd`].
struct ForgedRpcEndReader {
    component: ComponentDto,
    agent: ParsedAgentKey,
    id: OwnedAgentId,
}

/// How a [`ForgedRpcEndReader`] reads the `End` of a [`ForgedRpcEnd`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum ForgedRpcEndRead {
    /// Passes the `End` to `enrich-oplog-entries`.
    Enrich,
    /// Passes the `End` to `enrich-oplog-entries`, and loses the `End` of that call, so that the
    /// retry repairs the call from its `Start`.
    EnrichRepaired,
    /// Reads a `get-oplog` batch from the `End`.
    GetOplog,
    /// Opens a `search-oplog` search for `End` entries, whose first batch reads the window before
    /// the `End`, and in a second call reads its other batches.
    SearchOplog,
}

impl ForgedRpcEnd {
    const RPC_START: OplogIndex = OplogIndex::from_u64(60);
    const SESSION: OplogIndex = OplogIndex::from_u64(70);
    /// A `ToolResultContract` whose schema is a string.
    const CONTRACT: OplogIndex = OplogIndex::from_u64(80);
    const END: OplogIndex = OplogIndex::from_u64(120);
    const FAILED_UPDATE: OplogIndex = OplogIndex::from_u64(125);

    /// Starts an executor with agent sockets and the overrides that `extend` adds, and a target
    /// agent named after `name` whose oplog holds the `Start`, the session record, the contract,
    /// the `End` and the `FailedUpdate`.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        name: &str,
        extend: impl FnOnce(TestExecutorOverrides) -> TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        use golem_common::model::durable_stream::{
            DURABLE_STREAM_FORMAT_VERSION, StreamRegistrationInvocation, StreamSessionRecord,
            StreamSessionRemoteResultRecord,
        };
        use golem_common::model::oplog::payload::types::{
            RecordedRpcResult, RemoteResultReference,
        };
        use golem_common::model::oplog::{
            DurableFunctionType, HostResponseGolemRpcInvokeAndAwait, LogLevel, OplogPayload,
            ReplayDivergence, ReplayHostCall, ReplayStep, ToolResultContract, UpdateFailureClass,
        };
        use prost::Message;

        let ScopeCardTest {
            context,
            authority,
            executor,
        } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
            extend(overrides.with_agent_sockets())
        })
        .await?;
        let target_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target_agent = agent_key!("GolemHostApi", format!("{name}-target"));
        configure_scope_card_root(&authority, &target_component, &target_agent)?;
        let target = executor
            .start_agent(&target_component.id, target_agent)
            .await?;

        let session_key = StreamRegistrationInvocation::Local(uuid::Uuid::new_v4().into());
        let response = HostResponse::from(HostResponseGolemRpcInvokeAndAwait {
            result: RecordedRpcResult::Remote(RemoteResultReference {
                index: Self::SESSION,
                session_key: session_key.clone(),
            }),
        });
        // The start of the target returns before its initialization settles. A late entry would take
        // one of the fixed indexes that this fixture fills.
        poll_until(
            SETTLE_TIMEOUT,
            STATE_POLL_INTERVAL,
            "the initialization of the target to settle",
            || async {
                let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
                Ok(match history.last().map(|entry| &entry.entry) {
                    Some(PublicOplogEntry::AgentInvocationSettled(_)) => Ok(()),
                    _ => Err(history.describe()),
                })
            },
        )
        .await?;
        let tip = executor.get_oplog_last_index(&target).await?;
        assert!(tip < Self::RPC_START.as_u64());
        for index in (tip + 1)..=Self::FAILED_UPDATE.as_u64() {
            let timestamp = golem_common::model::Timestamp::now_utc();
            let entry = if index == Self::RPC_START.as_u64() {
                OplogEntry::Start {
                    timestamp,
                    parent_start_index: None,
                    function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                    invocation_id: None,
                    observational_owner: None,
                    request: None,
                    durable_function_type: DurableFunctionType::WriteRemote,
                    span_started: None,
                    denial: None,
                    creation_record: None,
                    tool_contract: None,
                }
            } else if index == Self::SESSION.as_u64() {
                let value = golem_common::schema::streaming::encode_recursive_stream_value(
                    &SchemaValue::String("the remote result".into()),
                    |_, _| Ok(0),
                )
                .map_err(|error| anyhow::anyhow!(error))?
                .encode_to_vec();
                OplogEntry::StreamSession {
                    timestamp,
                    entity_parent_start_index: None,
                    record: OplogPayload::Inline(Box::new(StreamSessionRecord::RemoteResult(
                        StreamSessionRemoteResultRecord {
                            format_version: DURABLE_STREAM_FORMAT_VERSION,
                            session_key: session_key.clone(),
                            result: value,
                            stream_mappings: vec![],
                        },
                    ))),
                    summary: None,
                    tool_contract: None,
                }
            } else if index == Self::CONTRACT.as_u64() {
                let contract = ToolResultContract {
                    result: Some(SchemaGraph::anonymous(SchemaType::string())),
                };
                OplogEntry::ToolResultContract {
                    timestamp,
                    digest: contract.digest().map_err(anyhow::Error::msg)?,
                    contract: OplogPayload::Inline(Box::new(contract)),
                }
            } else if index == Self::END.as_u64() {
                OplogEntry::end(
                    Self::RPC_START,
                    Some(OplogPayload::Inline(Box::new(response.clone()))),
                    false,
                    None,
                    None,
                    None,
                )
            } else if index == Self::FAILED_UPDATE.as_u64() {
                OplogEntry::FailedUpdate {
                    timestamp,
                    target_revision: target_component.revision,
                    details: Some("end".to_string()),
                    snapshot_assisted_details: None,
                    update_attempt_index: None,
                    snapshot_fault: None,
                    failure_class: UpdateFailureClass::Divergence,
                    divergence: Some(Box::new(ReplayDivergence {
                        oplog_index: Self::RPC_START,
                        expected: ReplayStep::HostCall(ReplayHostCall {
                            function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                                .to_string(),
                            durable_function_type: DurableFunctionType::WriteRemote.into(),
                            parent_start_index: None,
                            invocation_id: None,
                            observational_owner: None,
                            carries_request: false,
                            request: None,
                        }),
                        actual: ReplayStep::EndOfHistory(golem_schema::Empty {}),
                        mismatched: vec![],
                        replay_start: None,
                    })),
                }
            } else {
                OplogEntry::Log {
                    timestamp,
                    parent_start_index: None,
                    invocation: None,
                    level: LogLevel::Stderr,
                    context: String::new(),
                    message: "filler".to_string(),
                    trace_context: None,
                }
            };
            let added = executor
                .add_and_commit_oplog_entry(&target.agent_id(), entry)
                .await?;
            assert_eq!(added.as_u64(), index);
        }
        // The stop writes the status of the target now. A later background write would read the
        // oplog of the target and look up its retention during a call of the test.
        executor.stop_when_idle(&target, GATE_TIMEOUT).await?;
        let response = golem_common::serialization::serialize(&response)
            .map_err(|error| anyhow::anyhow!(error))?;
        Ok(Self {
            context,
            authority,
            executor,
            target,
            response,
        })
    }

    /// Starts a reader agent named `name`, whose grant covers the indexes of the oplog of the
    /// target in `windows`.
    async fn reader(
        &self,
        host_api_tests: &PrecompiledComponent,
        name: &str,
        windows: &[(OplogIndex, OplogIndex)],
    ) -> anyhow::Result<ForgedRpcEndReader> {
        let grants = std::iter::once("agent(?agent) @ * : view : *".to_string())
            .chain(windows.iter().map(|(start, end)| {
                format!("oplog(?env/*/*) @ * : read : start={start}:end={end}")
            }))
            .collect::<Vec<_>>();
        let component = self
            .executor
            .component_dep(&self.context.default_environment_id, host_api_tests)
            .name(name)
            .without_default_host_permissions("GolemHostApi")
            .grant(
                "GolemHostApi",
                parse_grants(&grants.iter().map(String::as_str).collect::<Vec<_>>()),
            )
            .store()
            .await?;
        let agent = agent_key!("GolemHostApi", name);
        // The target keeps its card as the reader's card becomes the root card.
        self.authority.add_card(
            self.authority
                .root_card()
                .expect("the previous card is the root card"),
        );
        let (_, id) = start_card_agent(&self.executor, &self.authority, &component, &agent).await?;
        Ok(ForgedRpcEndReader {
            component,
            agent,
            id,
        })
    }

    /// Reads the `End` as `reader` in the way `read` names, and gives `Ok(())` when the read
    /// succeeds and, for `get-oplog` and `search-oplog`, gives the `End` and the `FailedUpdate`.
    /// `before` runs before the call that reads the `End`, or for
    /// [`ForgedRpcEndRead::EnrichRepaired`] while the executor holds the `End` of the call.
    async fn read(
        &self,
        reader: &ForgedRpcEndReader,
        read: ForgedRpcEndRead,
        before: impl FnOnce(),
    ) -> Result<(), String> {
        let target = self.target.agent_id();
        let enrich = || {
            self.executor.invoke_and_await_typed::<Result<(), String>>(
                &reader.component,
                &reader.agent,
                "enrich_forged_end",
                data_value!(
                    target.clone(),
                    Self::END.as_u64(),
                    Self::RPC_START.as_u64(),
                    self.response.clone()
                ),
            )
        };
        let result = match read {
            ForgedRpcEndRead::Enrich => {
                before();
                enrich().await
            }
            ForgedRpcEndRead::EnrichRepaired => {
                invoke_losing_end(
                    &self.executor,
                    &reader.id.agent_id,
                    HostFunctionName::GolemApiEnrichOplogEntries,
                    enrich(),
                    before,
                )
                .await
            }
            ForgedRpcEndRead::GetOplog => {
                before();
                self.executor
                    .invoke_and_await_typed::<Result<Option<u64>, String>>(
                        &reader.component,
                        &reader.agent,
                        "read_oplog_batch_size",
                        data_value!(target.clone(), Self::END.as_u64()),
                    )
                    .await
                    .map(|batch| match batch {
                        Ok(Some(size))
                            if size > Self::FAILED_UPDATE.as_u64() - Self::END.as_u64() =>
                        {
                            Ok(())
                        }
                        batch => Err(format!(
                            "the batch does not hold the End and the FailedUpdate: {batch:?}"
                        )),
                    })
            }
            ForgedRpcEndRead::SearchOplog => {
                let opened = self
                    .executor
                    .invoke_and_await_typed::<Result<Option<Vec<u64>>, String>>(
                        &reader.component,
                        &reader.agent,
                        "search_oplog_result",
                        data_value!(target.clone(), "end"),
                    )
                    .await;
                match opened {
                    Ok(Ok(Some(_))) => {
                        before();
                        self.executor
                            .invoke_and_await_typed::<Result<Vec<u64>, String>>(
                                &reader.component,
                                &reader.agent,
                                "continue_kept_oplog_search",
                                data_value!(5u64),
                            )
                            .await
                            .map(|found| match found {
                                Ok(found)
                                    if found.contains(&Self::END.as_u64())
                                        && found.contains(&Self::FAILED_UPDATE.as_u64()) =>
                                {
                                    Ok(())
                                }
                                found => Err(format!(
                                    "the search did not find the End and the FailedUpdate: \
                                     {found:?}"
                                )),
                            })
                    }
                    opened => Ok(Err(format!("the search did not open: {opened:?}"))),
                }
            }
        };
        result.unwrap_or_else(|error| Err(format!("the invocation failed: {error:#}")))
    }
}

/// `enrich-oplog-entries` checks the grant for the `Start` of a passed RPC `End` whose response
/// refers to its remote result, before it reads that `Start`. The reader passes the `End` of a
/// [`ForgedRpcEnd`]. The attribution of the `End` reads a retained start after the `Start`, so it
/// neither checks nor reads the `Start`; the grant check and the public form read the whole oplog.
/// A reader whose grant covers the session record and the `End` but not the `Start` is refused,
/// and the call does not read the `Start`. A reader whose grant also covers the `Start` gets the
/// entry.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn oplog_enrichment_checks_the_grant_for_an_rpc_start_that_its_attribution_omitted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let forged = ForgedRpcEnd::start(
        deps,
        last_unique_id,
        host_api_tests,
        "omitted-rpc-start",
        |overrides| overrides,
    )
    .await?;
    let target = forged.target.agent_id();
    let session_and_end = (ForgedRpcEnd::SESSION, ForgedRpcEnd::END);
    let start = (ForgedRpcEnd::RPC_START, ForgedRpcEnd::RPC_START);

    let mut results = Vec::new();
    let mut all_reads = Vec::new();
    for (name, windows) in [
        ("rpc-start-ungranted", vec![session_and_end]),
        ("rpc-start-granted", vec![session_and_end, start]),
    ] {
        let reader = forged.reader(host_api_tests, name, &windows).await?;
        // The grant check, the attribution and the public form each look up the retention once.
        forged
            .executor
            .answer_next_oplog_retention(&target, OplogRetention::FULL);
        forged.executor.answer_next_oplog_retention(
            &target,
            retention_at(ForgedRpcEnd::RPC_START.as_u64() + 1),
        );
        let reads = forged.executor.oplog_service_reads(&target).len();
        let enriched = forged.read(&reader, ForgedRpcEndRead::Enrich, || {}).await;
        let reads = forged.executor.oplog_service_reads(&target)[reads..].to_vec();
        results.push((name, enriched, reads_index(&reads, ForgedRpcEnd::RPC_START)));
        all_reads.push((name, reads));
    }

    assert_eq!(
        results,
        vec![
            (
                "rpc-start-ungranted",
                Err("agent operation permission denied".to_string()),
                false
            ),
            ("rpc-start-granted", Ok(()), true),
        ],
        "the call reads the Start of the RPC only with a grant for it: {all_reads:?}"
    );
    Ok(())
}

/// A failure of the grant check backend in a guest oplog read traps the call, which leaves its
/// `Start` for the retry to repair. The reader reads the `End` of a [`ForgedRpcEnd`] in each way of
/// [`ForgedRpcEndRead`], with a grant for the whole oplog of the target. The grant checks of the
/// read set, of the attribution, of the public form and of the divergences resolve the identity of
/// the target, and so do the reads of the target oplog. Each identity read in a call fails
/// once in turn. A failure in a grant check traps the call once, and the retry reads the `End`. A
/// failure in another read reaches the caller, and the test counts these reads for each way of
/// reading. No call leaves its `Start` without a terminal.
#[test]
#[timeout("10m")]
#[tracing::instrument]
async fn a_guest_oplog_read_retries_a_grant_check_that_its_backend_failed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const IDENTITY_READ: &str = "read_identity";
    const FAILURE: &str = "the identity storage failed";
    const READS: [ForgedRpcEndRead; 4] = [
        ForgedRpcEndRead::Enrich,
        ForgedRpcEndRead::EnrichRepaired,
        ForgedRpcEndRead::GetOplog,
        ForgedRpcEndRead::SearchOplog,
    ];
    // A search reads windows of 100 indexes, and a get-oplog batch from the End checks the grant for
    // a page of 100 indexes from it.
    let windows = [(OplogIndex::INITIAL, OplogIndex::from_u64(300))];

    /// The `Error` entries of the oplog of `reader`, and its `Start`s without a terminal.
    async fn reader_oplog(
        executor: &TestWorkerExecutor,
        reader: &ForgedRpcEndReader,
    ) -> anyhow::Result<(usize, Vec<OplogIndex>)> {
        let oplog = executor.get_oplog(&reader.id, OplogIndex::INITIAL).await?;
        let errors = oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
            .count();
        let unfinished = oplog
            .iter()
            .filter(|entry| {
                matches!(entry.entry, PublicOplogEntry::Start(_))
                    && oplog.call(entry.oplog_index).ends.is_empty()
            })
            .map(|entry| entry.oplog_index)
            .collect();
        Ok((errors, unfinished))
    }

    let forged = ForgedRpcEnd::start(
        deps,
        last_unique_id,
        host_api_tests,
        "grant-backend-failure",
        |overrides| overrides,
    )
    .await?;

    // The reads of another reader count the target identity reads in each way of reading, and
    // the Error entries that a read adds without a failure, such as the loss of an End.
    let counter = forged
        .reader(host_api_tests, "grant-backend-failure-counter", &windows)
        .await?;
    let mut calls = Vec::new();
    for read in READS {
        let (errors_before, _) = reader_oplog(&forged.executor, &counter).await?;
        let start = std::sync::Mutex::new(0);
        let result = forged
            .read(&counter, read, || {
                *start.lock().unwrap() = forged
                    .executor
                    .oplog_service_call_count(&forged.target.agent_id, IDENTITY_READ)
            })
            .await;
        assert_eq!(
            result,
            Ok(()),
            "the reader has every grant that it needs: {read:?}"
        );
        let reads = forged
            .executor
            .oplog_service_call_count(&forged.target.agent_id, IDENTITY_READ)
            - *start.lock().unwrap();
        assert!(reads > 0, "{read:?} must exercise target identity reads");
        let (errors, _) = reader_oplog(&forged.executor, &counter).await?;
        calls.push((read, reads, errors - errors_before));
    }

    let mut outcomes = Vec::new();
    for (read, reads, base_errors) in calls {
        for failed in 0..reads {
            let reader = forged
                .reader(
                    host_api_tests,
                    &format!("grant-backend-failure-{read:?}-{failed}").to_lowercase(),
                    &windows,
                )
                .await?;
            let result = forged
                .read(&reader, read, || {
                    forged.executor.fail_identity_read_after(
                        &forged.target,
                        AgentMode::Durable,
                        failed,
                        FAILURE,
                    )
                })
                .await;
            let (errors, unfinished) = reader_oplog(&forged.executor, &reader).await?;
            outcomes.push((read, failed, result, errors - base_errors, unfinished));
        }
    }

    let unexpected = outcomes
        .iter()
        .filter(|(_, _, result, traps, unfinished)| {
            let expected = match result {
                Ok(()) => *traps == 1,
                Err(error) => error.contains(FAILURE) && *traps == 0,
            };
            !expected || !unfinished.is_empty()
        })
        .collect::<Vec<_>>();
    assert!(
        unexpected.is_empty(),
        "each failure traps the call once and the retry reads, or it reaches the caller, and each \
         Start gets a terminal: {unexpected:?} of {outcomes:?}"
    );
    for read in READS {
        assert!(
            outcomes.iter().any(|(call_read, _, result, traps, _)| {
                *call_read == read && result.is_ok() && *traps == 1
            }),
            "{read:?} must retry a failed grant check: {outcomes:?}"
        );
    }
    // The failures that reach the caller are not in a grant check. Each call resolves the target
    // before reading its oplog and checks its incarnation after reading it. Get-oplog also reads
    // the target status for its first batch. The search continuation reads two batches, including
    // its empty terminal batch. A failure in a grant check that reached the caller would add to
    // these counts.
    let caller_failures = READS.map(|read| {
        let count = outcomes
            .iter()
            .filter(|(call_read, _, result, ..)| *call_read == read && result.is_err())
            .count();
        (read, count)
    });
    assert_eq!(
        caller_failures,
        [
            (ForgedRpcEndRead::Enrich, 2),
            (ForgedRpcEndRead::EnrichRepaired, 2),
            (ForgedRpcEndRead::GetOplog, 3),
            (ForgedRpcEndRead::SearchOplog, 4),
        ],
        "only the failures that are not in a grant check reach the caller: {outcomes:?}"
    );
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        let enriched = invoke_losing_end(
            &executor,
            &worker.agent_id,
            HostFunctionName::GolemApiEnrichOplogEntries,
            executor.invoke_and_await_typed::<Result<(), String>>(
                &component,
                &agent,
                "enrich_forged_failed_update_result",
                data_value!(3u64, Some(3u64)),
            ),
            || {
                if revoke {
                    authority.revoke();
                }
            },
        )
        .await?;
        if revoke {
            assert_guest_error(
                &enriched,
                |error| error.contains("permission denied"),
                "the repair must check the revoked grant",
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
            !oplog.call(start_index).ends.is_empty(),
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
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| {
        overrides.with_environment_state(&environment_state_service)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("every-protected-agent-imports")
        .without_default_host_permissions("RelationalDatabases")
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;

    assert_protected_rdbms_imports(&executor, &authority, &component).await?;
    let caller = agent_key!("GolemHostApi", "every-protected-agent-import");
    assert_protected_agent_imports(&executor, &authority, &component, &caller).await?;
    let deployment_lookups = environment_state_service.agent_deployment_calls();
    assert_protected_oplog_config_and_webhook_imports(&executor, &component, &caller).await?;
    assert_eq!(
        environment_state_service.agent_deployment_calls(),
        deployment_lookups,
        "denied webhook registration and its repair must not look up a deployment"
    );
    assert_protected_agent_rpc_imports(&executor, &component, &caller).await?;
    assert_protected_tool_imports(&executor, &environment_state_service, &component, &caller)
        .await?;
    Ok(())
}

/// Every connection operation of each RDBMS returns a typed permission denial.
async fn assert_protected_rdbms_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let rdbms = agent_key!("RelationalDatabases", "every-protected-rdbms-import");
    start_card_agent(executor, authority, component, &rdbms).await?;
    for (method, address) in [
        ("postgres_operation_result", "postgres://127.0.0.1:9/probe"),
        ("mysql_operation_result", "mysql://127.0.0.1:9/probe"),
        ("ignite_operation_result", "ignite://127.0.0.1:9"),
    ] {
        let opened = executor
            .invoke_and_await_typed::<Result<String, String>>(
                component,
                &rdbms,
                method,
                data_value!("open", address, ""),
            )
            .await?;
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
                .invoke_and_await_typed::<Result<String, String>>(
                    component,
                    &rdbms,
                    method,
                    data_value!(operation, address, statement),
                )
                .await?;
            assert_guest_error(
                &denied,
                |error| error.to_ascii_lowercase().contains("permission"),
                &format!("{method} {operation} must return a typed permission denial"),
            );
        }
    }
    Ok(())
}

/// Agent enumeration, lookup, metadata and lifecycle operations are denied beyond self-view.
async fn assert_protected_agent_imports(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
    caller: &ParsedAgentKey,
) -> anyhow::Result<()> {
    start_card_agent(executor, authority, component, caller).await?;
    let target = agent_key!("GolemHostApi", "protected-target");
    let target_id = crate::agent::keyed_agent_id(component.environment_id, &target).agent_id;
    let caller_id = crate::agent::keyed_agent_id(component.environment_id, caller).agent_id;
    let denied_agents = executor
        .invoke_and_await_typed::<Result<u64, String>>(
            component,
            caller,
            "get_agents_next_result",
            data_value!("GolemHostApi"),
        )
        .await?;
    assert!(denied_agents.is_err(), "agent enumeration must be denied");
    let denied_self = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            caller,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    assert_eq!(denied_self, Ok(caller_id.to_string()));
    let denied_lookup = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            component,
            caller,
            "lookup_agent_id_result",
            data_value!("GolemHostApi", "protected-target"),
        )
        .await?;
    assert_guest_error(
        &denied_lookup,
        denied,
        "agent ID lookup must return a typed denial",
    );
    let denied_metadata = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            component,
            caller,
            "get_agent_metadata_result",
            data_value!(target_id.clone()),
        )
        .await?;
    assert_eq!(
        denied_metadata,
        Ok(false),
        "legacy agent metadata lookup must map denial to none"
    );
    let denied_self_fork = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            caller,
            "self_fork_result",
            data_value!(),
        )
        .await?;
    assert!(denied_self_fork.is_err(), "self fork must be denied");
    for (method, params) in [
        ("update_agent_result", data_value!(target_id.clone(), 1u64)),
        ("fork_agent_result", data_value!(caller_id.clone(), 0u64)),
        ("revert_agent_result", data_value!(target_id.clone(), 0u64)),
    ] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(component, caller, method, params)
            .await?;
        assert!(denied.is_err(), "agent operation {method} must be denied");
    }
    Ok(())
}

/// Oplog reads and searches, agent config lookups and webhook creation are denied.
async fn assert_protected_oplog_config_and_webhook_imports(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    caller: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let target = agent_key!("GolemHostApi", "protected-target");
    let target_id = crate::agent::keyed_agent_id(component.environment_id, &target).agent_id;
    let denied_read = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            caller,
            "read_oplog_result",
            data_value!(target_id.clone()),
        )
        .await?;
    assert!(denied_read.is_err(), "oplog read must be denied");
    let denied_search = executor
        .invoke_and_await_typed::<Result<Option<Vec<u64>>, String>>(
            component,
            caller,
            "search_oplog_result",
            data_value!(target_id, "payload"),
        )
        .await?;
    assert!(denied_search.is_err(), "oplog search must be denied");
    let denied_config = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            caller,
            "get_config_value_result",
            data_value!(vec!["private".to_string()]),
        )
        .await?;
    assert!(denied_config.is_err(), "agent config lookup must be denied");
    let promise = executor
        .invoke_and_await_typed::<PromiseId>(component, caller, "create_promise", data_value!())
        .await?;
    let worker = keyed_agent_id(component.environment_id, caller);
    for lose_end in [false, true] {
        let invocation = executor.invoke_and_await_typed::<Result<(), String>>(
            component,
            caller,
            "create_webhook_result",
            data_value!(promise.clone()),
        );
        let denied_webhook = if lose_end {
            invoke_losing_end(
                executor,
                &worker.agent_id,
                HostFunctionName::GolemAgentCreateWebhook,
                invocation,
                || {},
            )
            .await?
        } else {
            invocation.await?
        };
        assert_eq!(
            denied_webhook,
            Err("WebhookError::PermissionDenied".to_string())
        );
    }
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of("golem::agent::create_webhook");
    assert_eq!(starts.len(), 2);
    for start in starts {
        assert!(matches!(&start.entry, PublicOplogEntry::Start(call) if call.denial.is_some()));
        assert_eq!(history.call(start.oplog_index).ends.len(), 1);
    }
    Ok(())
}

/// Every outbound agent RPC entry point returns `RpcError::Denied`.
async fn assert_protected_agent_rpc_imports(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    caller: &ParsedAgentKey,
) -> anyhow::Result<()> {
    for method in [
        "outbound_agent_rpc_trigger_result",
        "outbound_agent_rpc_invoke_and_await_result",
    ] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
                caller,
                method,
                data_value!("GolemHostApi", "protected-target", "get_self_uri"),
            )
            .await?;
        assert_guest_error(
            &denied,
            self::denied,
            &format!("agent RPC {method} must return RpcError::Denied"),
        );
    }
    let denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            caller,
            "outbound_agent_rpc_schedule_result",
            data_value!("GolemHostApi", "protected-target", "get_self_uri"),
        )
        .await?;
    assert!(
        denied.as_ref().is_err_and(|error| error.contains("Denied")),
        "agent RPC outbound_agent_rpc_schedule_result must return RpcError::Denied, got {denied:?}"
    );
    Ok(())
}

/// Every tool RPC entry point returns `RpcError::Denied`.
async fn assert_protected_tool_imports(
    executor: &TestWorkerExecutor,
    environment_state_service: &TestEnvironmentStateService,
    component: &ComponentDto,
    caller: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let tool_component_id = ComponentId::new();
    let tool_name = "every-protected-tool";
    environment_state_service.deploy_tools(
        component,
        deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, tool_component_id, true)],
        ),
    );
    for method in [
        "tool_rpc_trigger_result",
        "tool_rpc_spawned_invoke_and_await_result",
        "tool_rpc_invoke_and_await_result",
    ] {
        let denied = executor
            .invoke_and_await_typed::<Result<(), String>>(
                component,
                caller,
                method,
                data_value!(tool_name, Vec::<String>::new(), "input"),
            )
            .await?;
        assert_guest_error(
            &denied,
            self::denied,
            &format!("tool RPC {method} must return RpcError::Denied"),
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        start_card_agent(&executor, &authority, &component, &agent).await?;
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
                .invoke_and_await_typed::<Result<String, String>>(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(operation, address.clone(), sql.clone()),
                )
                .await?;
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
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(
                    "connection-execute",
                    statement_address.clone(),
                    format!("CREATE SCHEMA {schema}")
                ),
            )
            .await?;
        if expected {
            assert_eq!(actual, Ok("execute".to_string()));
        } else {
            assert_guest_error(
                &actual,
                |error| error.contains("unsupported SQL requires an explicitly assigned"),
                "unsupported SQL must require an explicitly assigned grant",
            );
        }
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                .bind(&schema)
                .fetch_one(&pool)
                .await?;
        assert_eq!(exists, expected);

        for operation in ["connection-query", "transaction-query"] {
            let actual = executor
                .invoke_and_await_typed::<Result<String, String>>(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(
                        operation,
                        statement_address.clone(),
                        format!("SELECT * FROM {table}")
                    ),
                )
                .await?;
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
                .invoke_and_await_typed::<Result<String, String>>(
                    &component,
                    &agent,
                    "postgres_operation_result",
                    data_value!(operation, address.clone(), sql),
                )
                .await?;
            assert_guest_error(
                &denied,
                |error| {
                    error.contains("RDBMS permission denied")
                        && !error.contains("cannot safely determine SQL targets")
                },
                &format!("{case}: {sql} must fail ordinary table authorization"),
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| TestExecutorOverrides {
        // Keep the temporary sentinel on the same real PostgreSQL session.
        configure: Some(Arc::new(|config| config.rdbms.pool.max_connections = 1)),
        ..overrides
    })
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
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(operation, shadow_address.to_string(), statement.clone()),
            )
            .await?;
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
            let params = if bound {
                vec![input.clone()]
            } else {
                Vec::new()
            };
            let statements = vec![Statement {
                statement: statement.clone(),
                params,
                action: StatementAction::Execute,
                sleep: None,
            }]
            .to_value();
            let actual = executor
                .invoke_and_await_typed::<Result<String, String>>(
                    &component,
                    &agent,
                    "postgres_executions",
                    crate::raw_params(vec![statements]),
                )
                .await?;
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
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(
                    "connection-query",
                    shadow_address.to_string(),
                    format!("SELECT * FROM {target}")
                ),
            )
            .await?;
        assert_guest_error(
            &denied,
            |error| error.contains("RDBMS permission denied"),
            &target,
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
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(operation, shadow_address.to_string(), statement.clone()),
            )
            .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        start_card_agent(&executor, &authority, &component, &agent).await?;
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
                (
                    format!(
                        "SELECT to_regclass((SELECT '{schema}.allowed' WHERE {schema}.writer() > 0))"
                    ),
                    1,
                ),
            ] {
                let before: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
                    .fetch_one(&pool)
                    .await?;
                let result = executor
                    .invoke_and_await_typed::<Result<String, String>>(
                        &component,
                        &agent,
                        "postgres_operation_result",
                        data_value!(operation, address.clone(), statement.clone()),
                    )
                    .await?;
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
                    assert_guest_error(
                        &result,
                        |error| error.contains("explicitly assigned rdbms unanalyzed grant"),
                        &format!("{case}: {operation}: {statement}"),
                    );
                    let after: i32 =
                        sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
                            .fetch_one(&pool)
                            .await?;
                    assert_eq!(before, after, "denied expression must not execute");
                }
            }

            for (table, expected) in [("allowed", narrow), ("secret", false)] {
                let statement = format!(
                    "SELECT to_regclass('{schema}.allowed') IS NOT NULL FROM {schema}.{table}"
                );
                let result = executor
                    .invoke_and_await_typed::<Result<String, String>>(
                        &component,
                        &agent,
                        "postgres_operation_result",
                        data_value!(operation, address.clone(), statement.clone()),
                    )
                    .await?;
                if expected {
                    assert!(
                        result.is_ok(),
                        "{case}: {operation}: {statement}: {result:?}"
                    );
                } else {
                    assert_guest_error(
                        &result,
                        |error| {
                            error.contains("RDBMS permission denied")
                                && !error.contains("cannot safely determine SQL targets")
                                && !error.contains("explicitly assigned rdbms unanalyzed grant")
                        },
                        &format!("{case}: {operation}: {statement} must enforce table grants"),
                    );
                }
            }
        }
        let predicate = format!(
            "INSERT INTO {schema}.allowed VALUES (1) ON CONFLICT (id) WHERE {schema}.reader() > 0 DO NOTHING"
        );
        let result = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!("connection-execute", address.clone(), predicate),
            )
            .await?;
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
                    .invoke_and_await_typed::<Result<String, String>>(
                        &component,
                        &agent,
                        "postgres_operation_result",
                        data_value!(operation, shadow_address.to_string(), statement),
                    )
                    .await?;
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

        // An unsupported lookup must execute the original SQL, including its
        // search-path dispatch, only with explicit unanalyzed authority.
        let statement = format!(
            "SELECT to_regclass(CASE WHEN now('fallback') IS NOT NULL THEN '{schema}.allowed' END)"
        );
        let result = executor
            .invoke_and_await_typed::<Result<String, String>>(
                &component,
                &agent,
                "postgres_operation_result",
                data_value!(
                    "connection-query",
                    shadow_address.to_string(),
                    statement.clone()
                ),
            )
            .await?;
        if broad {
            assert_eq!(result, Ok("query".to_string()), "{case}: {statement}");
        } else {
            assert_guest_error(
                &result,
                |error| error.contains("explicitly assigned rdbms unanalyzed grant"),
                &format!("{case}: {statement}"),
            );
        }
        let after: i32 = sqlx::query_scalar(&format!("SELECT value FROM {schema}.secret"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            after,
            before + i32::from(broad),
            "only authorized original SQL must call the shadow now(text)"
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;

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
            let args = data_value!(operation, address.clone(), statement);
            let denied = invoke_losing_end(
                &executor,
                &worker.agent_id,
                function,
                executor.invoke_and_await_typed::<Result<String, String>>(
                    &component, &agent, method, args,
                ),
                || {},
            )
            .await?;
            assert_guest_error(
                &denied,
                |error| error.to_ascii_lowercase().contains("permission"),
                &format!("{method} {operation} must return a typed permission denial"),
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
                .invoke_and_await_typed::<Result<String, String>>(
                    &component,
                    &agent,
                    method,
                    data_value!(operation, address.clone(), ""),
                )
                .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_key!("BlobStore", "utf8-container-name");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    let result = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "blobstore_probe",
            data_value!("create-container", "valid.name", "", "", ""),
        )
        .await?;

    assert_eq!(result, Ok(()));
    Ok(())
}

/// Starts an executor with an environment state service and stores a component that grants
/// one backend of each remaining host-facing permission class.
async fn start_remaining_host_facing_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<(
    ScopeCardTest,
    ComponentDto,
    Arc<TestEnvironmentStateService>,
)> {
    let context = TestContext::new(last_unique_id);
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let test = ScopeCardTest::start_with(deps, context, |overrides| {
        overrides.with_environment_state(&environment_state_service)
    })
    .await?;
    let component = test
        .executor
        .component_dep(&test.context.default_environment_id, host_api_tests)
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
            config_entries(&[("k1", "visible"), ("k2", "hidden")]),
        )
        .grant("Environment", [env_permission("ALLOWED_ENV")])
        .grant(
            "KeyValue",
            [
                kv_permission("write", "allowed-store", "allowed-key"),
                kv_permission("read", "allowed-store", "allowed-key"),
            ],
        )
        .grant("WasiConfig", [config_permission("k1")])
        .grant(
            "GolemHostApi",
            parse_grants(&[
                "agent(?agent) @ * : view : *",
                "config(?agent) @ * : read : private",
                "oplog(?agent) @ * : read : *",
                "tool(?env/*) @ * : invoke : *",
            ]),
        )
        .store()
        .await?;
    Ok((test, component, environment_state_service))
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn remaining_host_facing_environment_permission_allows_its_backend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
        _,
    ) = start_remaining_host_facing_test(last_unique_id, deps, host_api_tests).await?;

    let environment = agent_key!("Environment", "allowed-environment");
    start_card_agent(&executor, &authority, &component, &environment).await?;
    for method in ["get_environment", "get_environment_p3"] {
        let visible = executor
            .invoke_and_await_typed::<Result<Vec<(String, String)>, String>>(
                &component,
                &environment,
                method,
                data_value!(),
            )
            .await?
            .expect("environment getter must remain available");
        assert!(
            visible
                .iter()
                .any(|(name, value)| name == "ALLOWED_ENV" && value == "visible")
        );
        assert!(visible.iter().all(|(name, _)| name != "DENIED_ENV"));
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn remaining_host_facing_key_value_permission_allows_its_backend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
        _,
    ) = start_remaining_host_facing_test(last_unique_id, deps, host_api_tests).await?;

    let key_value = agent_key!("KeyValue", "allowed-key-value");
    start_card_agent(&executor, &authority, &component, &key_value).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &key_value,
                "set_result",
                data_value!("allowed-store", "allowed-key", vec![1u8, 2, 3]),
            )
            .await?,
        Ok(())
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Option<Vec<u8>>, String>>(
                &component,
                &key_value,
                "get_result",
                data_value!("allowed-store", "allowed-key"),
            )
            .await?,
        Ok(Some(vec![1, 2, 3]))
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn remaining_host_facing_config_permission_allows_its_backend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
        _,
    ) = start_remaining_host_facing_test(last_unique_id, deps, host_api_tests).await?;

    let config = agent_key!("WasiConfig", "allowed-config");
    start_card_agent(&executor, &authority, &component, &config).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Option<String>, String>>(
                &component,
                &config,
                "get_result",
                data_value!("k1")
            )
            .await?,
        Ok(Some("visible".to_string()))
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn remaining_host_facing_oplog_and_tool_permissions_allow_their_backends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
        environment_state_service,
    ) = start_remaining_host_facing_test(last_unique_id, deps, host_api_tests).await?;

    let host = agent_key!("GolemHostApi", "allowed-oplog-and-tool");
    start_card_agent(&executor, &authority, &component, &host).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &host,
                "read_own_oplog_result",
                data_value!()
            )
            .await?,
        Ok(())
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &host,
                "search_own_oplog_result",
                data_value!("payload"),
            )
            .await?,
        Ok(())
    );

    let tool_name = "allowed-tool";
    environment_state_service.deploy_tools(
        &component,
        deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, component.id, true)],
        ),
    );
    for method in [
        "tool_rpc_trigger_result",
        "tool_rpc_spawned_invoke_and_await_result",
        "tool_rpc_invoke_and_await_result",
    ] {
        let tool_result = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &component,
                &host,
                method,
                data_value!(tool_name, Vec::<String>::new(), String::new()),
            )
            .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
            config_entries(&[("k1", "private-1"), ("k2", "private-2")]),
        )
        .with_env(
            "Environment",
            vec![("PRIVATE_ENV".to_string(), "must-not-leak".to_string())],
        )
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;

    assert_key_value_typed_default_denial(&executor, &authority, &component).await?;
    assert_blobstore_typed_default_denial(&executor, &authority, &component).await?;
    assert_config_typed_default_denial(&executor, &authority, &component).await?;
    assert_environment_filtered_by_default(&executor, &authority, &component).await?;
    assert_network_typed_default_denial(&executor, &authority, &component).await?;
    assert_http_typed_default_denial(&executor, &authority, &component).await?;
    assert_websocket_typed_default_denial(&executor, &authority, &component).await?;
    assert_rdbms_typed_default_denial(&executor, &authority, &component).await?;
    assert_rpc_and_oplog_typed_default_denial(&executor, &authority, &component).await?;
    Ok(())
}

/// KV and cache writes return typed denials.
async fn assert_key_value_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let key_value = agent_key!("KeyValue", "typed-denial-kv");
    start_card_agent(executor, authority, component, &key_value).await?;
    let kv_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &key_value,
            "set_result",
            data_value!("denied-bucket", "denied-key", vec![1u8, 2, 3]),
        )
        .await?;
    assert!(kv_denied.is_err(), "KV denial must be a typed error");
    let cache_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &key_value,
            "cache_set_result",
            data_value!("denied-cache-key", vec![1u8, 2, 3]),
        )
        .await?;
    assert!(
        cache_denied.is_err(),
        "cache KV denial must be a typed error"
    );
    Ok(())
}

/// A blobstore read returns a typed denial.
async fn assert_blobstore_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let blobstore = agent_key!("BlobStore", "typed-denial-blob");
    start_card_agent(executor, authority, component, &blobstore).await?;
    let blob_denied = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            component,
            &blobstore,
            "container_exists_result",
            data_value!("denied-container"),
        )
        .await?;
    assert!(blob_denied.is_err(), "blob denial must be a typed error");
    Ok(())
}

/// A config read returns a typed denial.
async fn assert_config_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let config = agent_key!("WasiConfig", "typed-denial-config");
    start_card_agent(executor, authority, component, &config).await?;
    let config_denied = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            component,
            &config,
            "get_result",
            data_value!("k1"),
        )
        .await?;
    assert!(
        config_denied.is_err(),
        "config denial must be a typed error"
    );
    Ok(())
}

/// The environment getters stay available but leave out ungranted variables.
async fn assert_environment_filtered_by_default(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let environment = agent_key!("Environment", "filtered-environment");
    start_card_agent(executor, authority, component, &environment).await?;
    for method in ["get_environment", "get_environment_p3"] {
        let visible = executor
            .invoke_and_await_typed::<Result<Vec<(String, String)>, String>>(
                component,
                &environment,
                method,
                data_value!(),
            )
            .await?
            .expect("environment access itself must remain available");
        assert!(visible.iter().all(|(name, _)| name != "PRIVATE_ENV"));
    }
    Ok(())
}

/// DNS and UDP return typed denials.
async fn assert_network_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let networking = agent_key!("Networking", "typed-denial-network");
    start_card_agent(executor, authority, component, &networking).await?;
    let dns_denied = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            component,
            &networking,
            "resolve_p3",
            data_value!("localhost"),
        )
        .await?;
    assert!(dns_denied.is_err(), "DNS denial must be a typed error");
    let udp_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &networking,
            "udp_send_p3",
            data_value!(9u16, vec![1u8]),
        )
        .await?;
    assert!(udp_denied.is_err(), "UDP denial must be a typed error");
    Ok(())
}

/// An HTTP send returns a typed denial.
async fn assert_http_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let http = agent_key!("RawWasiHttp", "typed-denial-http");
    start_card_agent(executor, authority, component, &http).await?;
    let http_denied = executor
        .invoke_and_await_typed::<Result<u16, String>>(
            component,
            &http,
            "dispatch_result",
            data_value!("127.0.0.1:9"),
        )
        .await?;
    assert!(http_denied.is_err(), "HTTP denial must be a typed error");
    Ok(())
}

/// A WebSocket connect returns a typed denial.
async fn assert_websocket_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let websocket = agent_key!("WebsocketTest", "typed-denial-websocket");
    start_card_agent(executor, authority, component, &websocket).await?;
    let websocket_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &websocket,
            "connect_result",
            data_value!("ws://127.0.0.1:9"),
        )
        .await?;
    assert!(
        websocket_denied.is_err(),
        "WebSocket denial must be a typed error"
    );
    Ok(())
}

/// Each RDBMS returns a typed denial.
async fn assert_rdbms_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let rdbms = agent_key!("RelationalDatabases", "typed-denial-rdbms");
    start_card_agent(executor, authority, component, &rdbms).await?;
    let rdbms_denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            &rdbms,
            "postgres_operation_result",
            data_value!(
                "connection-query",
                "postgres://127.0.0.1:9/denied",
                "SELECT * FROM denied_table"
            ),
        )
        .await?;
    assert!(rdbms_denied.is_err(), "RDBMS denial must be a typed error");
    let mysql_denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            &rdbms,
            "mysql_operation_result",
            data_value!(
                "connection-query",
                "mysql://127.0.0.1:9/denied",
                "SELECT * FROM denied_table"
            ),
        )
        .await?;
    assert!(mysql_denied.is_err(), "MySQL denial must be a typed error");
    let ignite_denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            component,
            &rdbms,
            "ignite_operation_result",
            data_value!(
                "connection-query",
                "ignite://127.0.0.1:9",
                "SELECT * FROM denied_table"
            ),
        )
        .await?;
    assert!(
        ignite_denied.is_err(),
        "Ignite denial must be a typed error"
    );
    Ok(())
}

/// Agent RPC and an own-oplog read return typed denials.
async fn assert_rpc_and_oplog_typed_default_denial(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let rpc = agent_key!("GolemHostApi", "typed-denial-rpc");
    start_card_agent(executor, authority, component, &rpc).await?;
    let rpc_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &rpc,
            "outbound_agent_rpc_trigger_result",
            data_value!("ScopeCardAgent", "never-started", "wallet_card_count"),
        )
        .await?;
    assert!(
        rpc_denied.is_err(),
        "agent RPC denial must be a typed error"
    );
    let oplog_denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            component,
            &rpc,
            "read_own_oplog_result",
            data_value!(),
        )
        .await?;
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
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| {
        overrides.with_environment_state(&environment_state_service)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .grant("GolemHostApi", scope_card_initial_permissions())
        .store()
        .await?;
    let tool_component_id = ComponentId::new();
    let tool_name = "scope-tool";
    environment_state_service.deploy_tools(
        &component,
        deployment_state(
            &AgentTypeName("GolemHostApi".to_string()),
            1,
            component.revision,
            &[(tool_name, tool_component_id, true)],
        ),
    );
    let agent = agent_key!("GolemHostApi", "denied-tool-invocation");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    // An owner of a component tool has no agent type, so the executor's active agents are
    // searched for one that runs the tool component.
    let tool_owner_count = || async {
        executor
            .active_agents()
            .snapshot()
            .await
            .into_iter()
            .filter(|(_, worker)| {
                worker.get_initial_worker_metadata().component_id == Some(tool_component_id)
            })
            .count()
    };
    assert_eq!(tool_owner_count().await, 0);
    let denied = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "tool_rpc_invoke_and_await_result",
            data_value!(tool_name, Vec::<String>::new(), String::new()),
        )
        .await?;
    assert_guest_error(&denied, self::denied, "unexpected tool invocation result");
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
async fn nested_secret_reveal_checks_hold_before_recording_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for mode in ["authority-failure", "denied", "allowed"] {
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        let mut inner = string_secret(context.default_environment_id, "nested-plaintext");
        inner.path = CanonicalAgentSecretPath(vec!["innerPath".to_string()]);
        let snapshot = |secret: &AgentSecret| SecretValuePayload {
            secret_id: secret.id.0,
            environment_id: secret.environment_id.0.into(),
            owner: SecretOwner::Environment,
            config_key: Some(secret.path.0.clone()),
            resolved_at: jiff::Timestamp::now(),
            category: None,
        };
        let mut outer = string_secret(context.default_environment_id, "unused");
        outer.secret_type =
            SchemaGraph::anonymous(SchemaType::option(SchemaType::secret(Default::default())));
        outer.secret_value = Some(SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::Secret(snapshot(&inner)))),
        });
        secrets.set_agent_secret(inner);
        secrets.set_agent_secret(outer.clone());
        let ScopeCardTest {
            context,
            authority,
            executor,
        } = ScopeCardTest::start_with(deps, context, |overrides| {
            overrides.with_environment_state(&secrets)
        })
        .await?;
        let mut grants = vec![
            secret_permission("hold", "secretPath"),
            secret_permission("reveal", "secretPath"),
        ];
        if mode != "denied" {
            grants.push(secret_permission("hold", "innerPath"));
        }
        let component = executor
            .component_dep(&context.default_environment_id, guest)
            .unique()
            .without_default_host_permissions("SharedTally")
            .grant("SharedTally", grants)
            .store()
            .await?;
        let agent = agent_key!("SharedTally", mode);
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        let args = build_input_record(vec![TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::secret(Default::default())),
            SchemaValue::Secret(snapshot(&outer)),
        )])?;
        let key = IdempotencyKey::fresh();
        let mut start_gate = executor
            .gate_after_next_append(&worker.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::GolemSecretsReveal,
                        ..
                    }
                )
            })
            .await;
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "reveal_nested_secret",
                args.clone(),
            )
            .await?;
        within(GATE_TIMEOUT, "nested reveal Start", start_gate.entered()).await?;
        assert_eq!(secrets.agent_secret_revision_calls(), 0);
        executor.commit_oplog(&worker.agent_id).await?;
        let prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = prefix.starts_of(SECRETS_REVEAL);
        assert_eq!(starts.len(), 1);
        let start = starts[0].oplog_index;
        assert_eq!(prefix.call(start).terminal_count(), 0);
        if mode == "authority-failure" {
            let extra = registry_test_card();
            let extra_id = extra.card_id();
            authority.add_card(extra.clone());
            executor.queue_card_install(&worker.agent_id, extra).await?;
            let mut check = authority.gate_check_cards(vec![extra_id]);
            drop(start_gate);
            within(
                GATE_TIMEOUT,
                "nested Hold authority synchronization",
                check.entered(),
            )
            .await??;
            assert_eq!(secrets.agent_secret_revision_calls(), 1);
            executor.commit_oplog(&worker.agent_id).await?;
            let failed_prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let call = failed_prefix.call(start);
            assert_eq!(call.terminal_count(), 0);
            assert!(call.deliveries.is_empty());
            assert!(call.discards.is_empty());
            authority.fail_gated_check_cards();
            check.release();
        } else {
            drop(start_gate);
        }
        let result: Result<bool, String> = within(
            CALL_TIMEOUT,
            "nested reveal result or repaired authority failure",
            executor.invoke_and_await_typed_with_key(
                &component,
                &agent,
                &key,
                "reveal_nested_secret",
                args.clone(),
            ),
        )
        .await??;
        if mode == "denied" {
            assert_eq!(
                result,
                Err("SecretError::Unavailable(\"secret permission denied\")".to_string())
            );
        } else {
            assert_eq!(result, Ok(true));
        }
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = history.starts_of(SECRETS_REVEAL);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].oplog_index, start);
        let call = history.call(start);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.cancellations.is_empty());
        assert!(call.discards.is_empty());
        if mode == "authority-failure" {
            let errors: Vec<_> = history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Error(error) if entry.oplog_index > start => {
                        Some((entry.oplog_index, error))
                    }
                    _ => None,
                })
                .collect();
            // The recorded error is the formatted cause chain of the card service's failure; the
            // public oplog has no typed form of it.
            let (failure_index, failure) = errors
                .iter()
                .find(|(_, error)| error.error.contains(INJECTED_CARD_SERVICE_FAILURE))
                .expect("the nested Hold failure must preserve the service error");
            assert_eq!(failure.retry_from, start);
            assert!(*failure_index < call.ends[0].oplog_index);
            assert!(
                errors.iter().all(|(_, error)| {
                    !error.error.contains("non-cancellable durable call")
                        && !error.error.contains("dropped without finish/cancel")
                }),
                "the failed Hold must not drop its non-cancellable durable call:\n{}",
                history.describe()
            );
        }
        let PublicOplogEntry::End(end) = &call.ends[0].entry else {
            unreachable!()
        };
        let response = HostResponseSecretRevealed::from_value(
            end.response
                .as_ref()
                .expect("nested reveal response")
                .value(),
        )?;
        assert_eq!(response.result.is_ok(), mode != "denied");
        assert!(!serde_json::to_string(&history)?.contains("nested-plaintext"));
        authority.revoke();
        let before_replay = secrets.agent_secret_revision_lookups();
        let executor = executor.restart(Teardown::Drop).await?;
        within(
            CALL_TIMEOUT,
            "nested reveal reconstruction",
            executor.invoke_and_await_typed::<u64>(&component, &agent, "total", data_value!()),
        )
        .await??;
        let replayed: Result<bool, String> = executor
            .invoke_and_await_typed_with_key(&component, &agent, &key, "reveal_nested_secret", args)
            .await?;
        assert_eq!(replayed, result);
        let lookups = secrets.agent_secret_revision_lookups();
        assert!(lookups.starts_with(&before_replay));
        for lookup in &lookups[before_replay.len()..] {
            assert_eq!(
                *lookup,
                (
                    AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                    AgentSecretReadMode::Historical
                )
            );
        }
        let replayed_history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&replayed_history).assert_settled();
        let replayed_starts = replayed_history.starts_of(SECRETS_REVEAL);
        assert_eq!(replayed_starts.len(), 1);
        assert_eq!(replayed_starts[0].oplog_index, start);
        let replayed_call = replayed_history.call(start);
        assert_eq!(replayed_call.ends.len(), 1);
        assert_eq!(replayed_call.deliveries.len(), 1);
        assert!(replayed_call.cancellations.is_empty());
        assert!(replayed_call.discards.is_empty());
    }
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
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_value = "secret-value-that-must-not-leak";
    environment_state_service
        .set_agent_secret(string_secret(context.default_environment_id, secret_value));
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| {
        overrides.with_environment_state(&environment_state_service)
    })
    .await?;

    let denied_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .grant(
            "SecretHandleAgent",
            [config_permission("*"), secret_permission("hold", "*")],
        )
        .store()
        .await?;
    let denied_agent = agent_key!("SecretHandleAgent", "denied-secret-reveal");
    start_card_agent(&executor, &authority, &denied_component, &denied_agent).await?;
    authority.reset_check_cards_count();

    let denied = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &denied_component,
            &denied_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
    assert_guest_error(
        &denied,
        |error| error.contains("Unavailable") && !error.contains(secret_value),
        "unexpected secret denial",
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
        .grant(
            "SecretHandleAgent",
            [
                config_permission("*"),
                secret_permission("hold", "*"),
                secret_permission("reveal", "secretPath"),
            ],
        )
        .store()
        .await?;
    let allowed_agent = agent_key!("SecretHandleAgent", "allowed-secret-reveal");
    let (_, allowed_id) =
        start_card_agent(&executor, &authority, &allowed_component, &allowed_agent).await?;
    authority.reset_check_cards_count();

    let allowed = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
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
        .invoke_and_await_typed::<Result<String, String>>(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
    assert_eq!(retried, Ok(secret_value.to_string()));
    assert!(
        environment_state_service.environment_owner_calls() >= lookups_before + 2,
        "the failed owner lookup is retried"
    );

    // Recovery repairs a reveal left without its End during an outage, and records no denial.
    let reveal_start = executor
        .get_oplog(&allowed_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| {
            matches!(entry, PublicOplogEntry::Start(start)
                if start.function_name == HostFunctionName::GolemSecretsReveal.to_string())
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
    let executor = start_with_overrides(
        deps,
        &context,
        scope_card_overrides(&authority).with_environment_state(&environment_state_service),
    )
    .await?;
    let repaired = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &allowed_component,
            &allowed_agent,
            "secret_id_result",
            data_value!(),
        )
        .await?;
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
    let repaired_end = HostResponseSecretRevealed::from_value(repaired_end.value())?;
    assert!(
        repaired_end.result.is_ok(),
        "outage was recorded as a denial"
    );

    // Without an environment owner the secret is unavailable, and no secret material is fetched.
    let fetches_before = environment_state_service.agent_secret_revision_calls();
    environment_state_service.remove_environment_owner(context.default_environment_id);
    let absent = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &allowed_component,
            &allowed_agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
    assert_guest_error(
        &absent,
        |error| error.contains("Unavailable"),
        "a secret without an environment owner must be unavailable",
    );
    assert_eq!(
        environment_state_service.agent_secret_revision_calls(),
        fetches_before,
        "an unavailable secret must not be fetched"
    );
    Ok(())
}

/// The value of the agent secret that the capability RPC tests seed.
const CAPABILITY_RPC_SECRET: &str = "capability-rpc-secret";

/// Starts an executor whose environment holds the capability RPC secret, and stores the
/// component of the `CapabilityRpcSender` agent.
async fn start_capability_rpc_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<(ScopeCardTest, ComponentDto)> {
    let context = TestContext::new(last_unique_id);
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    environment_state_service.set_agent_secret(string_secret(
        context.default_environment_id,
        CAPABILITY_RPC_SECRET,
    ));
    let test = ScopeCardTest::start_with(deps, context, |overrides| {
        overrides.with_environment_state(&environment_state_service)
    })
    .await?;
    let component = test
        .executor
        .component_dep(&test.context.default_environment_id, agent_sdk_rust)
        .unique()
        .grant("CapabilityRpcSender", scope_card_initial_permissions())
        .store()
        .await?;
    Ok((test, component))
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn capabilities_round_trip_between_agents(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
    ) = start_capability_rpc_test(last_unique_id, deps, agent_sdk_rust).await?;

    let sender = agent_key!("CapabilityRpcSender", "capability-round-trip");
    start_card_agent(&executor, &authority, &component, &sender).await?;
    let observations = executor
        .invoke_and_await_typed::<Result<(Vec<String>, bool, bool, bool, Option<String>), String>>(
            &component,
            &sender,
            "round_trip",
            data_value!("capability-round-trip-receiver"),
        )
        .await?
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
    assert_eq!(secret_observations[3], CAPABILITY_RPC_SECRET);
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
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn capabilities_codec_rejects_reuse(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (
        ScopeCardTest {
            authority,
            executor,
            ..
        },
        component,
    ) = start_capability_rpc_test(last_unique_id, deps, agent_sdk_rust).await?;

    let codec_sender = agent_key!("CapabilityRpcSender", "capability-codec-rejections");
    start_card_agent(&executor, &authority, &component, &codec_sender).await?;
    let errors = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &codec_sender,
            "codec_rejections",
            data_value!(),
        )
        .await?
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
#[timeout("2m")]
async fn concurrent_reveals_borrow_one_secret_without_serializing_the_guest(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(string_secret(
        context.default_environment_id,
        SNAPSHOT_SECRET_VALUE,
    ));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&secrets),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "concurrent-borrows");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemSecretsReveal,
                    ..
                }
            )
        })
        .await;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_digests_concurrently",
            data_value!(),
        )
        .await?;
    within(GATE_TIMEOUT, "first borrowed reveal Start", gate.entered()).await?;
    executor.commit_oplog(&worker.agent_id).await?;
    let prefix = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let first = prefix.starts_of(SECRETS_REVEAL)[0].oplog_index;
    let (entered, receipt) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::GolemSecretsReveal,
        first,
        false,
    );
    drop(gate);
    within(GATE_TIMEOUT, "first borrowed reveal End receipt", entered).await??;
    let overlap = poll_until(
        GATE_TIMEOUT,
        STATE_POLL_INTERVAL,
        "second borrowed reveal Start",
        || async {
            executor.commit_oplog(&worker.agent_id).await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(if history.starts_of(SECRETS_REVEAL).len() == 2 {
                Ok(())
            } else {
                Err("second reveal has not started while the first borrow is pending".to_string())
            })
        },
    )
    .await;
    let _ = receipt.send(());
    overlap?;
    let result: Vec<Result<String, String>> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_digests_concurrently",
            data_value!(),
        )
        .await?;
    let expected = vec![Ok(SNAPSHOT_SECRET_DIGEST.to_string()); 2];
    assert_eq!(result, expected);
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of(SECRETS_REVEAL);
    assert_eq!(starts.len(), 2);
    let PublicOplogEntry::Start(left) = &starts[0].entry else {
        unreachable!()
    };
    let PublicOplogEntry::Start(right) = &starts[1].entry else {
        unreachable!()
    };
    assert_eq!(left.request, right.request);
    assert_eq!(
        left.invocation_id.unwrap().anchor,
        right.invocation_id.unwrap().anchor
    );
    let methods = history.method_starts("reveal_secret_digests_concurrently");
    assert_eq!(methods.len(), 1);
    assert_eq!(left.invocation_id.unwrap().anchor, methods[0].oplog_index);
    assert_ne!(
        left.invocation_id.unwrap().ordinal,
        right.invocation_id.unwrap().ordinal
    );
    for start in starts {
        let call = history.call(start.oplog_index);
        assert_eq!(call.ends.len(), 1);
        assert_eq!(call.deliveries.len(), 1);
        assert!(call.discards.is_empty());
        assert!(call.cancellations.is_empty());
    }
    OplogShape::of(&history).assert_settled();
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    let executor = executor.restart(Teardown::Drop).await?;
    let _: Result<String, String> = executor
        .invoke_and_await_typed(&component, &agent, "secret_id_result", data_value!())
        .await?;
    let replayed: Vec<Result<String, String>> = executor
        .invoke_and_await_typed_with_key(
            &component,
            &agent,
            &key,
            "reveal_secret_digests_concurrently",
            data_value!(),
        )
        .await?;
    assert_eq!(replayed, expected);
    let lookups = secrets.agent_secret_revision_lookups();
    assert_eq!(
        &lookups[..2],
        &[(
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live
        ); 2]
    );
    assert_eq!(
        &lookups[2..],
        &[(
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Historical
        ); 2]
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of(SECRETS_REVEAL).len(), 2);
    OplogShape::of(&history).assert_settled();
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
    let environment_state_service = Arc::new(TestEnvironmentStateService::default());
    let secret_value = "snapshot-secret-value";
    let secret_digest = "c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490";
    environment_state_service
        .set_agent_secret(string_secret(context.default_environment_id, secret_value));
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| {
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            ..overrides
        }
        .with_environment_state(&environment_state_service)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .grant(
            "SecretHandleAgent",
            [
                config_permission("*"),
                secret_permission("hold", "*"),
                secret_permission("reveal", "secretPath"),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "snapshot-secret-handle");
    let (_, worker_id) = start_card_agent(&executor, &authority, &component, &agent).await?;
    authority.reset_check_cards_count();

    let before_restart = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "reveal_secret_digest",
            data_value!(),
        )
        .await?;
    assert_eq!(before_restart, Ok(secret_digest.to_string()));
    let owners_before_restart = environment_state_service.environment_owner_calls();
    assert!(
        owners_before_restart > 0,
        "the live reveal resolves the environment owner"
    );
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
    let reveal_snapshot = executor
        .wait_for_snapshot_after(&worker_id, constructor_snapshot, SETTLE_TIMEOUT)
        .await?;
    executor
        .reject_automatic_snapshots(&worker_id.agent_id, [reveal_snapshot])
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    authority.reset_check_cards_count();
    let after_restart = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "reveal_secret_digest",
            data_value!(),
        )
        .await?;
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
async fn snapshot_callback_reveals_are_unrecorded_and_recovery_does_not_reauthorize(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let plaintext = SNAPSHOT_SECRET_VALUE;
    secrets.set_agent_secret(string_secret(context.default_environment_id, plaintext));
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, context, |overrides| {
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            ..overrides
        }
        .with_environment_state(&secrets)
    })
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .unique()
        .without_default_host_permissions("SecretHandleAgent")
        .grant(
            "SecretHandleAgent",
            [
                config_permission("*"),
                secret_permission("hold", "*"),
                secret_permission("reveal", "secretPath"),
            ],
        )
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "snapshot-callback-reveal");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let initial = executor
        .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "check_reveal_during_snapshots",
            data_value!(),
        )
        .await?;
    output
        .wait_for_stdout("snapshot save reveal completed\n", SETTLE_TIMEOUT)
        .await?;
    let saved = executor
        .wait_for_snapshot_after(&worker, initial, SETTLE_TIMEOUT)
        .await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(before.starts_of(SECRETS_REVEAL).is_empty());
    OplogShape::of(&before).assert_settled();
    let snapshot = before
        .iter()
        .find(|entry| entry.oplog_index == saved)
        .expect("saved snapshot");
    let PublicOplogEntry::Snapshot(snapshot) = &snapshot.entry else {
        unreachable!()
    };
    let PublicSnapshotData::Raw(snapshot) = &snapshot.data else {
        panic!("expected raw Rust snapshot")
    };
    assert!(
        !snapshot
            .data
            .windows(plaintext.len())
            .any(|bytes| bytes == plaintext.as_bytes())
    );
    let digest = SNAPSHOT_SECRET_DIGEST.as_bytes();
    assert!(
        !snapshot
            .data
            .windows(digest.len())
            .any(|bytes| bytes == digest)
    );
    assert_eq!(secrets.agent_secret_revision_calls(), 1);
    authority.revoke();
    let executor = executor
        .restart_with(
            Teardown::Drop,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
                })),
                ..scope_card_overrides(&authority)
            }
            .with_environment_state(&secrets),
        )
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let mut events = executor.capture_output(&worker).await?;
    executor.resume(&worker, true).await?;
    output
        .wait_for_stdout("snapshot load reveal completed\n", SETTLE_TIMEOUT)
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(history.starts_of(SECRETS_REVEAL).is_empty());
    OplogShape::of(&history).assert_settled();
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        2,
        "recovery reveals without a new Hold/Reveal decision"
    );
    let denied: Result<String, String> = executor
        .invoke_and_await_typed(&component, &agent, "reveal_secret_result", data_value!())
        .await?;
    assert_eq!(
        denied,
        Err("SecretError::Unavailable(\"secret permission denied\")".to_string())
    );
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        history.starts_of(SECRETS_REVEAL).len(),
        1,
        "only the new live denial is durable"
    );
    OplogShape::of(&history).assert_settled();
    assert!(!serde_json::to_string(&history)?.contains(plaintext));
    Ok(())
}

/// How often a test reads an oplog or the executor's agent cache again while it waits for a state.
const STATE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The secret revisions that the successful reveals of `oplog` recorded, in oplog order.
fn revealed_revisions(oplog: &[PublicOplogEntryWithIndex]) -> Vec<AgentSecretRevision> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.response.as_ref(),
            _ => None,
        })
        .filter_map(|response| HostResponseSecretRevealed::from_value(response.value()).ok())
        .filter_map(|response| response.result.ok())
        .collect()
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
    let mut secret = string_secret(context.default_environment_id, "first-revision");
    environments.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })
        .with_environment_state(&environments),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, wasm)
        .store()
        .await?;
    let agent = agent_key!("SecretHandleAgent", "revision-rotation");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let metadata = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "secret_metadata_result",
            data_value!(),
        )
        .await?;
    assert!(
        metadata
            .as_ref()
            .is_ok_and(|metadata| metadata.contains("version: None")),
        "the held handle selects no fixed revision: {metadata:?}"
    );
    let identity = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "secret_id_result",
            data_value!(),
        )
        .await?;

    // One invocation reveals, waits on a promise while the secret rotates, and reveals again.
    let release = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &agent,
            "disguise_cancellation_promise",
            data_value!(),
        )
        .await?;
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
    poll_until(
        CALL_TIMEOUT,
        STATE_POLL_INTERVAL,
        "the first reveal to record its revision",
        || async {
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(if revealed_revisions(&oplog).is_empty() {
                Err(oplog.describe())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, CALL_TIMEOUT)
        .await?;
    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("second-revision".into()));
    environments.set_agent_secret(secret.clone());
    executor
        .complete_promise(&worker.environment_id, &release, vec![1])
        .await?;
    let across_rotation = executor
        .invoke_and_await_typed_with_key::<Vec<Result<String, String>>>(
            &component,
            &agent,
            &key,
            "reveal_across_rotation",
            input,
        )
        .await?;
    assert_eq!(
        across_rotation,
        vec![Ok("first-revision".into()), Ok("second-revision".into())],
        "each live reveal selects the revision that is current at the time"
    );

    // Rotate once more, then reconstruct the agent.
    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("third-revision".into()));
    environments.set_agent_secret(secret);
    let lookups_before_restart = environments.agent_secret_revision_lookups().len();
    let executor = executor.restart(Teardown::Drop).await?;
    let fresh = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "reveal_secret_result",
            data_value!(),
        )
        .await?;
    assert_eq!(fresh, Ok("third-revision".into()));
    let restored_identity = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "secret_id_result",
            data_value!(),
        )
        .await?;
    let metadata = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &component,
            &agent,
            "secret_metadata_result",
            data_value!(),
        )
        .await?;

    // Rotation and reconstruction keep the held handle.
    assert_eq!(
        identity, restored_identity,
        "rotation must not change the held secret identity"
    );
    assert!(
        metadata
            .as_ref()
            .is_ok_and(|metadata| metadata.contains("version: None")),
        "the restored handle selects no fixed revision: {metadata:?}"
    );

    // Replay re-materializes each completed reveal at its recorded revision.
    assert_eq!(
        &environments.agent_secret_revision_lookups()[lookups_before_restart..],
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
    assert_eq!(
        revealed_revisions(&history)
            .into_iter()
            .map(AgentSecretRevision::get)
            .collect::<Vec<_>>(),
        vec![0, 1, 2],
        "each reveal records the revision it selected"
    );
    Ok(())
}

/// The value of the secret that the disguise tests hold. No stand-in token or public oplog entry
/// may contain it.
const DISGUISED_SECRET_VALUE: &str = "never-disguised-plaintext";

/// The durable function of a secret disguise, as the public oplog names it.
const SECRETS_DISGUISE: &str = "golem::secrets::disguise::disguise";

/// How long a test watches the guest output to show that no disguise call completes while the
/// shared mapping commit is held.
const NO_EARLY_DISGUISE_WINDOW: Duration = Duration::from_secs(1);

/// The shard epoch at which another owner takes the agent's oplog over, and at which the shard
/// is then assigned back to the executor.
const TAKEOVER_EPOCH: u64 = 1;

/// The incarnation of the shard manager that assigns the shard back after a takeover.
const REASSIGNING_INCARNATION_ID: &str = "5eed0000-0000-4000-8000-000000000001";

fn is_stand_in_created(entry: &OplogEntry) -> bool {
    matches!(entry, OplogEntry::SecretStandInCreated { .. })
}

/// A `SecretHandleAgent` that may hold, but not reveal, the secret at `secretPath`. The card
/// service answers from `authority`. The executor never commits by operation count and does not
/// flush the agent status, so a gated commit holds the stand-in mapping.
struct SecretDisguiseFixture {
    authority: Arc<ScopeCardAuthority>,
    environments: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
}

impl SecretDisguiseFixture {
    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        wasm: &PrecompiledComponent,
        snapshots: SnapshotPolicy,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let authority = Arc::new(ScopeCardAuthority::default());
        let environments = Arc::new(TestEnvironmentStateService::default());
        environments.set_agent_secret(string_secret(
            context.default_environment_id,
            DISGUISED_SECRET_VALUE,
        ));
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = snapshots.clone();
                config.oplog.max_operations_before_commit = u64::MAX;
                config.agent_status_flush.enabled = false;
            })),
            ..scope_card_overrides(&authority)
        }
        .with_environment_state(&environments);
        let executor = start_with_local_resume_and(deps, &context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, wasm)
            .unique()
            .without_default_host_permissions("SecretHandleAgent")
            .grant(
                "SecretHandleAgent",
                [config_permission("*"), secret_permission("hold", "*")],
            )
            .store()
            .await?;
        let agent = agent_key!("SecretHandleAgent", "disguise-recovery");
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        Ok(Self {
            authority,
            environments,
            executor,
            component,
            agent,
            worker,
        })
    }

    /// Drops the executor and starts it again on the same storage, so the agent is
    /// reconstructed from its oplog.
    async fn restart(self) -> anyhow::Result<Self> {
        let executor = self.executor.restart(Teardown::Drop).await?;
        Ok(Self { executor, ..self })
    }

    /// Holds the next commit of a `SecretStandInCreated` entry of the agent.
    async fn gate_mapping_commit(&self) -> AgentInitializationEnqueueGateHandle {
        self.executor
            .gate_before_next_oplog_commit(&self.worker.agent_id, is_stand_in_created)
            .await
    }

    /// Disguises the held secret `count` times concurrently in one invocation, and returns the
    /// stand-in tokens. A refusal of any call fails with the guest's error text.
    async fn disguise(&self, count: u32) -> anyhow::Result<Vec<String>> {
        self.executor
            .invoke_and_await_typed::<Vec<Result<String, String>>>(
                &self.component,
                &self.agent,
                "disguise_secret_results",
                data_value!(count),
            )
            .await?
            .into_iter()
            .map(|result| result.map_err(anyhow::Error::msg))
            .collect()
    }

    /// The stand-in token that the guest kept from its last successful disguise.
    async fn saved_stand_in(&self) -> anyhow::Result<Option<String>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "saved_secret_stand_in",
                data_value!(),
            )
            .await
    }

    /// The mappings of the `SecretStandInCreated` entries in the stored oplog of `agent_id`, in
    /// oplog order.
    async fn stand_in_mappings(&self, agent_id: &AgentId) -> Vec<SecretStandInMapping> {
        self.executor
            .stored_oplog(agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::SecretStandInCreated { mapping, .. } => Some(*mapping),
                _ => None,
            })
            .collect()
    }

    /// The oplog index of the agent's first `SecretStandInCreated` entry.
    async fn first_mapping_index(&self) -> OplogIndex {
        let position = self
            .executor
            .stored_oplog(&self.worker.agent_id)
            .await
            .iter()
            .position(is_stand_in_created)
            .expect("the agent has committed a stand-in mapping");
        OplogIndex::from_u64(position as u64 + 1)
    }

    /// Waits until the agent is idle, then checks its disguise history: `mapping_count`
    /// committed mappings, one `End` for every disguise `Start`, and no secret material fetched.
    async fn assert_history(&self, mapping_count: usize) -> anyhow::Result<()> {
        self.executor
            .wait_for_status(&self.worker, AgentStatus::Idle, CALL_TIMEOUT)
            .await?;
        let entries = self.executor.stored_oplog(&self.worker.agent_id).await;
        assert_eq!(
            entries
                .iter()
                .filter(|entry| is_stand_in_created(entry))
                .count(),
            mapping_count,
            "the number of committed stand-in mappings"
        );
        let disguise_starts = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                matches!(
                    entry,
                    OplogEntry::Start {
                        function_name: HostFunctionName::GolemSecretsDisguise,
                        ..
                    }
                )
            })
            .map(|(position, _)| OplogIndex::from_u64(position as u64 + 1));
        for start in disguise_starts {
            let ends = entries
                .iter()
                .filter(|entry| {
                    matches!(entry, OplogEntry::End { start_index, .. } if *start_index == start)
                })
                .count();
            assert_eq!(ends, 1, "every settled disguise Start has one End");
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

    // A tool and a middleware guest of the agent try to disguise the held secret.
    let active = fixture
        .executor
        .active_agent(&fixture.worker)
        .await
        .expect("the disguising agent is active");
    let metadata =
        owner_component_metadata(&active, fixture.component.id, fixture.component.revision).await?;
    let executable = ExecutableTarget::new(fixture.component.id, fixture.component.revision);
    let tool = ToolName::try_from("disguise-probe").unwrap();
    let middleware = ToolMiddlewareName::try_from("disguise-probe").unwrap();
    let occurrences = [
        (
            AgentEntity::Tool(tool.clone()),
            ToolActivation::new(
                executable.clone(),
                "test:disguise-probe",
                fixture.agent.agent_type.clone(),
                tool,
                fixture.executor.context.account_id,
            )
            .filesystem(FilesystemCapability::Incapable)
            .build(),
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
                    assert_eq!(
                        environments.environment_owner_calls(),
                        lookups,
                        "an entity guest's disguise must not resolve the owner's authority"
                    );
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

    // The agent still reuses its committed token, and mints no other.
    assert_eq!(fixture.disguise(1).await?, vec![token]);
    fixture.assert_history(1).await?;

    // Each entity refusal is recorded as an unsupported invocation.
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
        .filter_map(|response| PublicSecretDisguised::from_value(response.value()).ok())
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
            .invoke_and_await_typed::<PromiseId>(
                &fixture.component,
                &fixture.agent,
                "disguise_cancellation_promise",
                data_value!(),
            )
            .await?;
        let mut output = fixture
            .executor
            .make_worker_log_event_stream(&fixture.worker)
            .await?;
        let mut commit = fixture.gate_mapping_commit().await;
        let mut calling = Box::pin(
            fixture
                .executor
                .invoke_and_await_typed::<(bool, Option<Result<String, String>>)>(
                    &fixture.component,
                    &fixture.agent,
                    "disguise_cancel_creator",
                    data_value!(release.clone(), with_waiter),
                ),
        );
        tokio::select! {
            _ = commit.entered() => {}
            result = &mut calling => panic!("disguise finished before its commit: {result:?}"),
        }

        // The guest drops the creator's disguise while its mapping commit is held.
        let mut completing = Box::pin(fixture.executor.complete_promise(
            &fixture.component.environment_id,
            &release,
            vec![1],
        ));
        let mut completion_finished = false;
        within(
            CALL_TIMEOUT,
            "the cancellation of the disguise creator",
            async {
                let canceled = output.wait_for_stdout("disguise creator canceled\n", CALL_TIMEOUT);
                tokio::pin!(canceled);
                tokio::select! {
                    result = &mut canceled => result?,
                    result = &mut completing => {
                        result?;
                        completion_finished = true;
                        (&mut canceled).await?;
                    }
                }
                anyhow::Ok(())
            },
        )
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
        let (canceled, follower) = calling.await?;
        assert!(canceled, "the real guest dropped its initiating future");
        if with_waiter {
            assert_eq!(follower, Some(Ok(fixture.disguise(1).await?.remove(0))));
        } else {
            assert_eq!(follower, None);
        }

        // The Store-owned mint commits once, inside the drain of the cancelled invocation.
        fixture
            .executor
            .wait_for_status(&fixture.worker, AgentStatus::Idle, CALL_TIMEOUT)
            .await?;
        let entries = fixture
            .executor
            .stored_oplog(&fixture.worker.agent_id)
            .await;
        let mapping_index = entries
            .iter()
            .position(is_stand_in_created)
            .expect("the cancelled creator's mapping is committed");
        let settlement_index = entries
            .iter()
            .rposition(|entry| matches!(entry, OplogEntry::AgentInvocationSettled { .. }))
            .expect("the cancelled invocation settles");
        assert!(
            mapping_index < settlement_index,
            "the Store-owned mint is part of the invocation drain"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| is_stand_in_created(entry))
                .count(),
            1
        );
        assert!(
            entries
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Cancelled { .. })),
            "the creator's disguise call is recorded as cancelled"
        );

        // The committed token survives a restart.
        let token = fixture.disguise(1).await?.remove(0);
        let fixture = fixture.restart().await?;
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
    let mut output = fixture
        .executor
        .make_worker_log_event_stream(&fixture.worker)
        .await?;
    let mut commit = fixture.gate_mapping_commit().await;
    let mut disguising = Box::pin(fixture.disguise(3));
    tokio::select! {
        _ = commit.entered() => {}
        result = &mut disguising => panic!("disguise returned before its mapping commit: {result:?}"),
    }

    // While the shared mapping commit is held, no call completes and no mapping is stored.
    assert!(futures::poll!(&mut disguising).is_pending());
    assert_pending_for(
        &mut output.wait_for_stdout("disguise call completed\n", SETTLE_TIMEOUT),
        NO_EARLY_DISGUISE_WINDOW,
        "no individual call may complete before the shared mapping commit",
    )
    .await;
    assert!(
        fixture
            .stand_in_mappings(&fixture.worker.agent_id)
            .await
            .is_empty(),
        "the held mapping is not stored"
    );

    // Concurrent authorized calls share one committed token.
    commit.release();
    let tokens = disguising.await?;
    assert_eq!(tokens.len(), 3);
    assert!(
        tokens.iter().all(|token| token == &tokens[0]),
        "concurrent authorized calls share one committed token"
    );
    fixture.assert_history(1).await?;

    // Replay of the completed disguise performs no current authority lookup.
    let owner_lookups = fixture.environments.environment_owner_calls();
    let fixture = fixture.restart().await?;
    let saved = fixture.saved_stand_in().await?;
    assert_eq!(saved, Some(tokens[0].clone()));
    assert_eq!(
        fixture.environments.environment_owner_calls(),
        owner_lookups,
        "completed disguise replay performs no current authority lookup"
    );
    assert_eq!(fixture.disguise(1).await?, vec![tokens[0].clone()]);
    fixture.assert_history(1).await?;

    // A live reuse of the committed token checks hold again.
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
    assert!(
        refused.to_string().contains("HoldDenied"),
        "unexpected refusal: {refused:#}"
    );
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

    // Disguises inside snapshot callbacks mint no mapping.
    let initial = fixture
        .executor
        .wait_for_snapshot_after(&fixture.worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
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
    fixture
        .executor
        .wait_for_snapshot_after(&fixture.worker, initial, SETTLE_TIMEOUT)
        .await?;
    fixture.assert_history(0).await?;

    // Snapshot recovery restores no token.
    let fixture = fixture.restart().await?;
    let mut events = fixture.executor.capture_output(&fixture.worker).await?;
    let saved = fixture.saved_stand_in().await?;
    assert_eq!(saved, None);
    assert_snapshot_recovery_loaded(&mut events).await;
    fixture.assert_history(0).await?;

    // A snapshot after a live mint restores and reuses its token.
    let token = fixture.disguise(1).await?.remove(0);
    let mint_index = fixture.first_mapping_index().await;
    fixture
        .executor
        .wait_for_snapshot_after(&fixture.worker, mint_index, SETTLE_TIMEOUT)
        .await?;
    let fixture = fixture.restart().await?;
    let mut events = fixture.executor.capture_output(&fixture.worker).await?;
    let saved = fixture.saved_stand_in().await?;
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
        let initial_snapshot = fixture
            .executor
            .wait_for_snapshot_after(&fixture.worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
            .await?;
        let token = fixture.disguise(1).await?.remove(0);
        let mint_snapshot = fixture
            .executor
            .wait_for_snapshot_after(&fixture.worker, initial_snapshot, SETTLE_TIMEOUT)
            .await?;
        if restore_before_mint {
            fixture
                .executor
                .reject_automatic_snapshots(&fixture.worker.agent_id, [mint_snapshot])
                .await?;
        }
        let fixture = fixture.restart().await?;
        let mut events = fixture.executor.capture_output(&fixture.worker).await?;
        let saved = fixture.saved_stand_in().await?;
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
        let mappings = fixture.stand_in_mappings(&fixture.worker.agent_id).await;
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
    let mut gate = fixture.gate_mapping_commit().await;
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
    let OplogEntry::SecretStandInCreated {
        mapping: pending, ..
    } = gate.entry()
    else {
        panic!("expected a pending mapping hint");
    };
    assert!(
        fixture
            .stand_in_mappings(&fixture.worker.agent_id)
            .await
            .is_empty(),
        "the pending mapping is not stored before its commit"
    );

    // Crash while the mapping commit is held, then retry the invocation with its key.
    let fixture = SecretDisguiseFixture {
        executor: fixture.executor.crash_at_gate(gate).await?,
        ..fixture
    };
    let results = fixture
        .executor
        .invoke_and_await_typed_with_key::<Vec<Result<String, String>>>(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(3u32),
        )
        .await?;

    // The retry mints a new token, shared by every call.
    assert_eq!(results.len(), 3);
    let token = results[0].as_ref().expect("the retried disguise succeeds");
    assert_ne!(
        token, &pending.stand_in,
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
            .invoke_and_await_typed::<Vec<Result<String, String>>>(
                &fixture.component,
                &fixture.agent,
                "disguise_secret_read_only",
                data_value!(),
            )
            .await
    };

    // A read-only invocation cannot mint a token.
    let refused = read_only().await?;
    assert_eq!(refused.len(), 1);
    assert_guest_error(
        &refused[0],
        |error| error.contains("StandInUnavailable"),
        "a read-only disguise without a committed mapping must be refused",
    );
    fixture.assert_history(0).await?;

    // After a live mint, a read-only invocation reuses the committed token.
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
    fixture.saved_stand_in().await?;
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

    // The disguise End is stored after its mapping, and its completion is not delivered.
    let start = gate.start_index();
    let entries = fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await;
    assert!(
        matches!(
            &entries[start.as_u64() as usize - 1],
            OplogEntry::Start {
                function_name: HostFunctionName::GolemSecretsDisguise,
                ..
            }
        ),
        "the gated End belongs to the disguise call"
    );
    assert!(
        entries.iter().any(
            |entry| matches!(entry, OplogEntry::End { start_index, .. } if *start_index == start)
        ),
        "the disguise End is stored"
    );
    assert!(
        !entries.iter().any(|entry| matches!(
            entry,
            OplogEntry::CompletionDelivered { start_index, .. } if *start_index == start
        )),
        "the disguise completion is not delivered"
    );
    let token = entries
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::SecretStandInCreated { mapping, .. } => Some(mapping.stand_in.clone()),
            _ => None,
        })
        .expect("the mapping is committed before End");

    // Crash at the gate, then retry the invocation with its key.
    let owner_lookups = fixture.environments.environment_owner_calls();
    let fixture = SecretDisguiseFixture {
        executor: fixture.executor.crash_at_gate(gate).await?,
        ..fixture
    };
    let result = fixture
        .executor
        .invoke_and_await_typed_with_key::<Vec<Result<String, String>>>(
            &fixture.component,
            &fixture.agent,
            &key,
            "disguise_secret_results",
            data_value!(1u32),
        )
        .await?;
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
    let mut commit = fixture.gate_mapping_commit().await;
    let mut disguising = Box::pin(fixture.disguise(3));
    tokio::select! {
        _ = commit.entered() => {}
        result = &mut disguising => panic!("disguise escaped its uncommitted hint: {result:?}"),
    }
    assert!(futures::poll!(&mut disguising).is_pending());

    // Another owner takes the oplog over while the mapping commit is held.
    take_agent_oplog_over_at_epoch(
        deps,
        &fixture.executor.context,
        &fixture.worker,
        TAKEOVER_EPOCH,
    )
    .await?;
    commit.release();
    let error = within(CALL_TIMEOUT, "the refused disguise invocation", disguising)
        .await?
        .expect_err("a refused mapping commit must not return a token");

    // The refused commit publishes neither a token nor a recoverable mapping.
    let error = format!("{error:#}");
    assert!(
        error.contains("ShardingNotReady") || error.contains("Sharding not ready"),
        "{error}"
    );
    assert!(
        fixture
            .stand_in_mappings(&fixture.worker.agent_id)
            .await
            .is_empty(),
        "the refused mapping is not recoverable"
    );
    assert_eq!(fixture.environments.agent_secret_revision_calls(), 0);

    // After the fenced agent retires and the shard is assigned back, a disguise mints anew.
    poll_until(
        CALL_TIMEOUT,
        STATE_POLL_INTERVAL,
        "the fenced agent to leave the cache",
        || async {
            Ok(
                if fixture.executor.worker_is_cached(&fixture.worker).await {
                    Err("the agent is cached".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;
    let assigned = fixture
        .executor
        .client
        .clone()
        .assign_shards(AssignShardsRequest {
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(ShardId { value: 0 }),
                epoch: TAKEOVER_EPOCH,
            }],
            number_of_shards: 1,
            revision: 1,
            incarnation_id: REASSIGNING_INCARNATION_ID.into(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ),
        "{assigned:?}"
    );
    let recovered = fixture.disguise(3).await?;
    assert_eq!(recovered, vec![recovered[0].clone(); 3]);
    fixture.assert_history(1).await?;
    Ok(())
}

/// Arms a probe that runs after the next instance preparation of `fork` and resolves stand-in
/// tokens there: `inherited`, a forged and a malformed token are refused for a disguise and for
/// a host client before any owner lookup, and `minted` resolves for a disguise with one owner
/// lookup. The returned receiver fires when every check has passed.
fn probe_fork_stand_in_resolution(
    executor: &TestWorkerExecutor,
    fork: &OwnedAgentId,
    environments: Arc<TestEnvironmentStateService>,
    inherited: String,
    minted: String,
) -> oneshot::Receiver<()> {
    let (checked, completed) = oneshot::channel();
    executor.probe_next_instance_preparation(
        &fork.agent_id,
        |_| Box::pin(async { Ok(()) }),
        move |store| {
            Box::pin(async move {
                store
                    .run_concurrent(async move |accessor| {
                        let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
                        let owners_before = environments.environment_owner_calls();
                        for token in [
                            inherited,
                            format!("golem_secret_{}", "00".repeat(32)),
                            "not-a-token".into(),
                        ] {
                            assert_eq!(
                                resolve_secret(
                                    &accessor,
                                    SecretEgressSource::StandIn(&token),
                                    SecretEgressOperation::<()>::Disguise
                                )
                                .await?,
                                Err(SecretEgressError::StandInUnavailable),
                                "a reconstructed live fork must refuse inherited, forged and malformed tokens"
                            );
                            assert_eq!(
                                resolve_secret(
                                    &accessor,
                                    SecretEgressSource::StandIn(&token),
                                    SecretEgressOperation::HostClient {
                                        destination: http_target("https://api.example.com")
                                            .unwrap()
                                            .into(),
                                        location: (),
                                        revision: None,
                                    }
                                )
                                .await?,
                                Err(SecretEgressError::StandInUnavailable),
                            );
                        }
                        assert_eq!(
                            environments.environment_owner_calls(),
                            owners_before,
                            "token refusal precedes owner lookup for both operations"
                        );
                        assert_eq!(
                            resolve_secret(
                                &accessor,
                                SecretEgressSource::StandIn(&minted),
                                SecretEgressOperation::<()>::Disguise
                            )
                            .await?,
                            Ok(SecretEgressResolution::Disguise),
                            "the fork's newly authorized token resolves after another real restart"
                        );
                        assert_eq!(environments.environment_owner_calls(), owners_before + 1);
                        Ok::<_, WorkerExecutorError>(())
                    })
                    .await
                    .map_err(|error| {
                        WorkerExecutorError::runtime(format!(
                            "fork resolver probe failed: {error}"
                        ))
                    })??;
                checked.send(()).unwrap();
                Ok(())
            })
        },
    );
    completed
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
        let snapshot_policy = if snapshots {
            SnapshotPolicy::EveryNInvocation { count: 1 }
        } else {
            SnapshotPolicy::Disabled
        };
        let fixture =
            SecretDisguiseFixture::new(last_unique_id, deps, wasm, snapshot_policy).await?;
        let source_token = fixture.disguise(1).await?.remove(0);
        fixture.assert_history(1).await?;
        if snapshots {
            let mapping_index = fixture.first_mapping_index().await;
            fixture
                .executor
                .wait_for_snapshot_after(&fixture.worker, mapping_index, SETTLE_TIMEOUT)
                .await?;
        }

        // The fork delivers the source's completed disguise, and mints its own token live.
        let cutoff = fixture.executor.oplog_max_index(&fixture.worker).await?;
        let fork = fixture
            .executor
            .fork_worker(&fixture.worker, cutoff)
            .await?;
        let mut events = fixture.executor.capture_output(&fork).await?;
        let historical = invoke_and_await_agent_by_id(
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
        let fresh = invoke_and_await_agent_by_id(
            &fixture.executor,
            &fixture.component,
            &fork,
            None,
            "disguise_secret_results",
            data_value!(1u32),
        )
        .await?
        .into_typed::<Vec<Result<String, String>>>()?
        .into_iter()
        .next()
        .expect("one disguise result")
        .map_err(anyhow::Error::msg)?;
        assert_ne!(
            fresh, source_token,
            "a live fork disguise cannot reuse its source holder's token"
        );

        // The fork's oplog keeps the source's mapping and adds its own, for the same secret.
        fixture
            .executor
            .wait_for_status(&fork, AgentStatus::Idle, CALL_TIMEOUT)
            .await?;
        let mappings = fixture.stand_in_mappings(&fork.agent_id).await;
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].holder, fixture.worker.agent_id);
        assert_eq!(mappings[0].stand_in, source_token);
        assert_eq!(mappings[1].holder, fork.agent_id);
        assert_eq!(mappings[1].stand_in, fresh);
        assert_eq!(
            mappings[0].identity, mappings[1].identity,
            "forking changes the holder, not the secret owner"
        );

        // After a restart, the reconstructed fork resolves only its own token.
        let fixture = fixture.restart().await?;
        let probed = probe_fork_stand_in_resolution(
            &fixture.executor,
            &fork,
            fixture.environments.clone(),
            source_token,
            fresh,
        );
        invoke_and_await_agent_by_id(
            &fixture.executor,
            &fixture.component,
            &fork,
            None,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;
        within(
            GATE_TIMEOUT,
            "the fork reconstruction to run the armed resolver probe",
            probed,
        )
        .await??;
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
    fixture.saved_stand_in().await?;
    fixture.assert_history(0).await?;
    let before_mint = fixture.executor.oplog_max_index(&fixture.worker).await?;
    let original = fixture.disguise(1).await?.remove(0);
    fixture.assert_history(1).await?;

    // Revert to before the mint, then reconstruct the agent.
    fixture
        .executor
        .revert(
            &fixture.worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: before_mint,
            }),
        )
        .await?;
    let fixture = fixture.restart().await?;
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
    let fixture = fixture.restart().await?;
    fixture.saved_stand_in().await?;

    // The mapping hint and the disguise End render the secret path, never the token or value.
    let history = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    let starts = history
        .starts_of(SECRETS_DISGUISE)
        .into_iter()
        .map(|entry| entry.oplog_index)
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
    assert!(!serde_json::to_string(&history)?.contains(DISGUISED_SECRET_VALUE));

    // Oplog search finds the hint by its kind and path, without the token.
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
                .any(|entry| matches!(entry.entry, PublicOplogEntry::SecretStandInCreated(_))),
            "searching {query:?} finds the mapping hint"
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

    // Reverting to the hint leaves the disguise incomplete; the retained hint repairs it.
    let hint = history
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::SecretStandInCreated(_)))
        .expect("the public oplog has the mapping hint");
    fixture
        .executor
        .revert(
            &fixture.worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: hint,
            }),
        )
        .await?;
    let fixture = fixture.restart().await?;
    assert_eq!(fixture.disguise(1).await?, vec![token]);
    assert_eq!(
        fixture
            .stand_in_mappings(&fixture.worker.agent_id)
            .await
            .len(),
        1,
        "the retained hint repairs the incomplete call without reminting"
    );
    assert_eq!(fixture.environments.agent_secret_revision_calls(), 0);
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn golem_host_agent_operations_are_typed_and_denied_by_default(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;

    let denied_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .name("gated-host-api-denied")
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;
    let denied_agent = agent_key!("GolemHostApi", "host-operation-denied");
    let (_, denied_agent_id) =
        start_card_agent(&executor, &authority, &denied_component, &denied_agent).await?;

    let denied_get_next = executor
        .invoke_and_await_typed::<Result<u64, String>>(
            &denied_component,
            &denied_agent,
            "get_agents_next_result",
            data_value!("GolemHostApi"),
        )
        .await?;
    assert!(
        denied_get_next.is_err(),
        "get-next must return a typed denial"
    );
    let denied_self_metadata = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &denied_component,
            &denied_agent,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    assert_eq!(
        denied_self_metadata,
        Ok(denied_agent_id.agent_id.to_string())
    );
    let denied_lookup = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            &denied_component,
            &denied_agent,
            "lookup_agent_id_result",
            data_value!("GolemHostApi", "other"),
        )
        .await?;
    assert_guest_error(
        &denied_lookup,
        denied,
        "agent ID lookup must return a typed denial",
    );
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let workers_before_denied_fork = executor
        .get_running_workers_metadata(&denied_component.environment_id, &agent_type, None)
        .await?
        .len();
    let denied_fork = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &denied_component,
            &denied_agent,
            "self_fork_result",
            data_value!(),
        )
        .await?;
    assert!(denied_fork.is_err(), "fork must return a typed denial");
    assert_eq!(
        executor
            .get_running_workers_metadata(&denied_component.environment_id, &agent_type, None)
            .await?
            .len(),
        workers_before_denied_fork,
        "fork authorization must run before creating the forked agent"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn golem_host_agent_operations_are_allowed_when_granted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;

    let allowed_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .name("gated-host-api-allowed")
        .without_default_host_permissions("GolemHostApi")
        .grant(
            "GolemHostApi",
            parse_grants(&[
                "agent(?env/*/*) @ * : view : *",
                "agent(?agent) @ * : fork :",
            ]),
        )
        .store()
        .await?;
    let allowed_agent = agent_key!("GolemHostApi", "host-operation-allowed");
    let (_, allowed_agent_id) =
        start_card_agent(&executor, &authority, &allowed_component, &allowed_agent).await?;

    assert!(
        executor
            .invoke_and_await_typed::<Result<u64, String>>(
                &allowed_component,
                &allowed_agent,
                "get_agents_next_result",
                data_value!("GolemHostApi"),
            )
            .await?
            .is_ok()
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<String, String>>(
                &allowed_component,
                &allowed_agent,
                "get_self_metadata_result",
                data_value!(),
            )
            .await?,
        Ok(allowed_agent_id.agent_id.to_string())
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<bool, String>>(
                &allowed_component,
                &allowed_agent,
                "lookup_agent_id_result",
                data_value!("GolemHostApi", "host-operation-allowed"),
            )
            .await?,
        Ok(true)
    );
    let absent_agent = agent_key!("GolemHostApi", "lookup-does-not-create");
    let absent_id = keyed_agent_id(allowed_component.environment_id, &absent_agent);
    assert!(
        executor
            .get_worker_metadata_opt(&absent_id)
            .await?
            .is_none()
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<bool, String>>(
                &allowed_component,
                &allowed_agent,
                "lookup_agent_id_result",
                data_value!("GolemHostApi", "lookup-does-not-create"),
            )
            .await?,
        Ok(false)
    );
    assert!(
        executor
            .get_worker_metadata_opt(&absent_id)
            .await?
            .is_none()
    );
    let unknown_type = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            &allowed_component,
            &allowed_agent,
            "lookup_agent_id_result",
            data_value!("UnknownLookupType", "unused"),
        )
        .await?;
    assert_remote_agent_error(
        &unknown_type,
        RemoteAgentErrorKind::InvalidType,
        "an unknown lookup type must return its typed error",
    );
    let invalid_constructor = executor
        .invoke_and_await_typed::<Result<bool, String>>(
            &allowed_component,
            &allowed_agent,
            "lookup_agent_id_result",
            data_value!("TcpGc", "missing-early-argument"),
        )
        .await?;
    assert_remote_agent_error(
        &invalid_constructor,
        RemoteAgentErrorKind::InvalidInput,
        "an invalid lookup constructor must return its typed error",
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<bool, String>>(
                &allowed_component,
                &allowed_agent,
                "lookup_agent_id_result",
                data_value!("EphemeralPromise", "lookup-does-not-create"),
            )
            .await?,
        Ok(false),
        "an ephemeral type has no keyed agent to look up"
    );
    let allowed_fork = executor
        .invoke_and_await_typed::<Result<String, String>>(
            &allowed_component,
            &allowed_agent,
            "self_fork_result",
            data_value!(),
        )
        .await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
    let (root_card_id, worker) =
        start_card_agent(&executor, &authority, &component, &agent).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &agent,
        &agent,
        "get_environment_after_promise",
        |release| data_value!(release, p3),
    )
    .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    revoke_and_queue(&executor, &authority, &worker, root_card_id).await?;

    let environment = held
        .release_and_await::<Result<Vec<(String, String)>, String>>(&executor, &component, &agent)
        .await?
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
async fn p2_environment_observes_revocation_at_the_next_host_boundary(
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
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_environment_observes_revocation_at_the_next_host_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let held = hold_invocation(
        &executor,
        &component,
        &agent,
        &agent,
        "get_environment_before_promise",
        |release| data_value!(release, p3),
    )
    .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    executor.check_oplog_is_queryable(&worker).await?;
    authority.revoke();
    let executor = executor.restart(Teardown::Drop).await?;

    let environment = held
        .release_and_await::<Result<Vec<(String, String)>, String>>(&executor, &component, &agent)
        .await?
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
async fn p2_environment_replay_uses_the_recorded_filtered_result(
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
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn p3_environment_replay_uses_the_recorded_filtered_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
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
mod non_serial_imports;
mod recorded_rpc_denial_replay;
pub mod secret_egress;
mod socket_policy;
mod unreadable_card_replay;
mod verify_mac;
mod wallet_boundary;
mod websocket_egress;

const CARD_LIVENESS_FUNCTION: &str = "golem::permissions::types::card-liveness";

async fn start_card_handle_agent(
    executor: &TestWorkerExecutor,
    authority: &ScopeCardAuthority,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
) -> anyhow::Result<(ComponentDto, ParsedAgentKey, OwnedAgentId)> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&["card(*) @ * : revoke : *", "card(*) @ * : install : *"]),
        )
        .store()
        .await?;
    let agent = agent_key!("ScopeCardAgent", agent_name);
    let (_, worker) = start_card_agent(executor, authority, &component, &agent).await?;
    Ok((component, agent, worker))
}

async fn use_kept_child(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
) -> anyhow::Result<Vec<String>> {
    executor
        .invoke_and_await_typed::<Vec<String>>(component, agent, "use_kept_child", data_value!())
        .await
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let (component, holder, holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "self-revoked-handle-holder",
    )
    .await?;
    let (parent_id, child_id) = executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?;
    assert_ne!(parent_id, child_id);
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["ok", "ok"],
        "a live child handle must be usable"
    );

    // The parent's subtree is the parent, the kept child and the grandchild that the first use
    // derived.
    let revoked = executor
        .invoke_and_await_typed::<u32>(&component, &holder, "revoke_kept_parent", data_value!())
        .await?;
    assert_eq!(revoked, 3);
    assert_eq!(
        use_kept_child(&executor, &component, &holder).await?,
        vec!["card-revoked", "card-revoked"],
        "the cached handle of a child revoked by the parent's cascade must report card-revoked"
    );

    let executor = executor.restart(Teardown::Drop).await?;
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
        .invoke_and_await_typed::<String>(
            &component,
            &holder,
            "install_kept_child",
            data_value!(target.agent_id),
        )
        .await?;
    assert_eq!(
        install, "card-revoked",
        "installing a revoked card must fail before the transfer starts"
    );

    let oplog = executor
        .get_oplog(&holder_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog
            .starts_of("golem::permissions::wallet::install-card-transfer")
            .len(),
        0,
        "a refused install must not start a transfer"
    );
    // Every operation on a persistent handle records one liveness check: keeping the cards
    // inspects the template and the parent, derives from the parent and reads both ids, each of
    // the three uses inspects and derives from the child, and the install checks the child.
    assert_eq!(oplog.starts_of(CARD_LIVENESS_FUNCTION).len(), 12);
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &sender,
            "send_derived_card",
            data_value!(receiver_name),
        )
        .await?;
    assert_eq!(received, vec!["ok", "ok"]);

    authority.revoke_runtime_cards_externally();
    let executor = executor.restart(Teardown::Drop).await?;

    // Reconstructing the receiver replays its use of the received card against the recorded
    // liveness. A registry lookup during replay would now report the card revoked, so the
    // replayed invocation would diverge from its recorded result.
    let wallet_cards = executor
        .invoke_and_await_typed::<u32>(&component, &receiver, "wallet_card_count", data_value!())
        .await?;
    assert_eq!(wallet_cards, 1);
    let oplog = executor
        .get_oplog(&receiver_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(oplog.starts_of(CARD_LIVENESS_FUNCTION).len(), 2);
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "externally-revoked-handle-holder",
    )
    .await?;
    let (_, child_id) = executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?;
    let kept_id = executor
        .invoke_and_await_typed::<SchemaCardId>(&component, &holder, "kept_child_id", data_value!())
        .await?;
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
    assert_worker_error!(
        accessor.expect_err("the id accessor of a revoked card must trap"),
        WorkerExecutorError::InvocationFailed { error, .. }
            if normalized_error_contains(error.message(), "cardrevoked"),
        "the accessor trap must name the revocation"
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let (component, holder, holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "late-revoked-derive-parent-holder",
    )
    .await?;
    executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(None::<String>),
        )
        .await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "late-expired-derive-parent-holder",
    )
    .await?;
    let (_, child_id) = executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(Some("PT5S".to_string())),
        )
        .await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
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
    let parent = concrete_card(Vec::new(), "inspect", None);
    let parent_id = parent.card_id();
    authority.add_card(parent.clone());
    executor
        .queue_card_install(&holder_worker.agent_id, parent)
        .await?;
    assert!(
        executor
            .invoke_and_await_typed::<bool>(
                &component,
                &holder,
                "has_card",
                data_value!(SchemaCardId::from(parent_id.0))
            )
            .await?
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
        let derive_authority = concrete_card(Vec::new(), "derive", None);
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
    let executor = executor.restart(Teardown::Drop).await?;
    assert!(
        executor
            .invoke_and_await_typed::<bool>(
                &component,
                &holder,
                "has_card",
                data_value!(SchemaCardId::from(parent_id.0))
            )
            .await?,
        "reconstruction must replay the recorded refusal"
    );
    assert_eq!(
        authority.create_card_count.load(Ordering::SeqCst),
        created_before + 2,
        "replay of the recorded refusal must not create the card again"
    );
    Ok(())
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
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let (component, holder, _holder_worker) = start_card_handle_agent(
        &executor,
        &authority,
        &context,
        host_api_tests,
        "expiring-handle-holder",
    )
    .await?;
    executor
        .invoke_and_await_typed::<(SchemaCardId, SchemaCardId)>(
            &component,
            &holder,
            "keep_derived_cards",
            data_value!(Some("PT10S".to_string())),
        )
        .await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&[
                "card(*) @ * : install : *",
                "env(*/*/*/*/*) @ * : read : GOL905",
            ]),
        )
        .grant("ScopeCardAgent", [env_permission("GOL905_SCOPED")])
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "template-deriver");
    let target = agent_key!("ScopeCardAgent", "template-recipient");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let mut results = Vec::new();
    for source in ["concrete", "template", "wallet"] {
        let key = IdempotencyKey::fresh();
        let result = executor
            .invoke_and_await_typed_with_key::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>(
                &component,
                &caller,
                &key,
                "derive_and_install_template",
                data_value!(target_worker.agent_id, source.to_string()),
            )
            .await?;
        for (name, passed) in &result.2 {
            assert!(passed, "{source}: {name}");
        }
        results.push((source.to_string(), key, result));
    }
    let installed = executor
        .invoke_and_await_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?;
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
            .invoke_and_await_typed_with_key::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>(
                &component,
                &caller,
                &key,
                "derive_and_install_template",
                data_value!(target_worker.agent_id, source),
            )
            .await?;
        assert_eq!(actual, expected);
    }
    let restored = executor
        .invoke_and_await_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?;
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
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant(
            "ScopeCardAgent",
            parse_grants(&[
                "card(*) @ * : install : *",
                "env(*/*/*/*/*) @ * : read : GOL905",
            ]),
        )
        .grant("ScopeCardAgent", [env_permission("GOL905_SCOPED")])
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "repaired-template-deriver");
    let target = agent_key!("ScopeCardAgent", "repaired-template-recipient");
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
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
    within(
        SETTLE_TIMEOUT,
        "the source transfer append gate",
        gate.entered(),
    )
    .await?;
    let created_before_crash = authority.create_card_count.load(Ordering::SeqCst);
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor =
        moonbit::start_local_card_transfer_executor(deps, &context, authority.clone()).await?;
    let (_, _, checks) = executor
        .invoke_and_await_typed_with_key::<(SchemaCardId, SchemaCardId, Vec<(String, bool)>)>(
            &component,
            &caller,
            &key,
            "derive_and_install_template",
            data_value!(target_worker.agent_id, "template".to_string()),
        )
        .await?;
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
        .invoke_and_await_typed::<Vec<(SchemaCardId, Vec<SchemaCardId>, String)>>(
            &component,
            &target,
            "installed_template_grants",
            data_value!(),
        )
        .await?;
    assert_eq!(installed.len(), 1);
    Ok(())
}

/// A source revokes a card of its wallet through the registry. A never-live fork cut after
/// the revoke, updated to its own revision, reproduces the recorded revoke result: the registry
/// sees no further revoke and no card creation, and the update succeeds. Recording the revoked
/// cards in the local card cache is allowed, since it reaches no peer.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_completed_revoke_replays_on_a_never_live_fork_without_a_registry_mutation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_with_overrides(
        deps,
        &context,
        scope_card_overrides(&authority).with_agent_sockets(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("ScopeCardAgent", |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.extend(scope_card_initial_permissions());
            positive.push(parse_polymorphic_permission("card(*) @ * : revoke : *").unwrap());
        })
        .store()
        .await?;
    let source = agent_key!("ScopeCardAgent", "never-live-revoke");
    configure_scope_card_root(&authority, &component, &source)?;
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let target_card = registry_test_card();
    let target_card_id = target_card.card_id();
    authority.add_card(target_card.clone());
    executor
        .queue_card_install(&source_id.agent_id, target_card)
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &source,
            "revoke_card_by_id",
            data_value!(SchemaCardId::from(target_card_id.0)),
        )
        .await?;
    assert_eq!(authority.revoke_card_count(), 1);
    let created = authority.create_card_count.load(Ordering::SeqCst);
    let cut = crate::never_live::tip(&executor, &source_id).await?;

    let fork = executor.fork_worker_never_live(&source_id, cut).await?;
    executor
        .auto_update_worker(&fork, component.revision, false)
        .await?;
    let outcomes =
        crate::never_live::settled_update_outcomes(&executor, &fork, OplogIndex::NONE).await?;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert!(
        matches!(outcomes[0].entry, PublicOplogEntry::SuccessfulUpdate(_)),
        "{outcomes:?}"
    );
    assert_eq!(authority.revoke_card_count(), 1);
    assert_eq!(authority.create_card_count.load(Ordering::SeqCst), created);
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
        .grant(
            "FileSystem",
            parse_grants(&[
                "filesystem(?component/FileSystem(*)) @ * : write : /typed.txt",
                "filesystem(?component/GolemHostApi(*)) @ * : write : /other-type.txt",
            ]),
        )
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
        assert_guest_error(
            &denied,
            |error| error.contains("not permitted"),
            &agent.to_string(),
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
