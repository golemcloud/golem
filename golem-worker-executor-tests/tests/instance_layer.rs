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

//! White-box integration tests for the entity execution substrate beneath tool invocation.
//!
//! Component storage, owner startup, and ordinary agent calls use [`TestDsl`]. Tests whose
//! expectations concern an entity Store, owner lane, invocation scope, or pinned activation then
//! cross the public DSL boundary deliberately: those concepts are executor internals and cannot be
//! exercised through a public tool call without also testing the routing adapter above them.

use crate::Tracing;
use async_trait::async_trait;
use golem_common::base_model::json::NormalizedJsonValue;
use golem_common::model::InterruptKind;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentTypeName, ParsedAgentKey, ResolvedOwnerContext,
};
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::application::ApplicationName;
use golem_common::model::caller::Caller;
use golem_common::model::card::{
    Card, CardId, CardManagedByRuntimeDerived, PolymorphicPermissionPattern, ScopeCard, StoredCard,
    parse_permission_fields, parse_polymorphic_permission,
};
use golem_common::model::component::{
    AgentFilePath, AgentFilePermissions, ComponentDto, ComponentId, ComponentName,
    ComponentRevision, InitialAgentFile,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::{
    AgentEntity, EntityActivation, EntityActivationPolicy, EntityInvocationDescriptor,
    EntityInvocationId, EntityInvocationPlan, EntityInvocationPlanLayer,
    EntityInvocationPlanReference, EntityInvocationRequest, EntityInvocationScope,
    ExecutableTarget, FilesystemCapability, InvocationExecutionMode, OwnedAgentEntityId,
    ToolInvocationDescriptor, ToolMiddlewareName, ToolOutputContract,
};
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::{
    RecordedToolResult, SerializableEntityBodyExecution, SerializablePermissionCardLiveness,
    SerializableToolOperationTerminal,
};
use golem_common::model::oplog::payload::{
    HostRequest, HostRequestEntityInvocation, HostRequestNoInput,
    HostRequestPermissionCardLiveness, HostResponse, HostResponseEntityInvocation,
    HostResponsePermissionCardLiveness, HostResponsePermissionWallet,
};
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, OplogEntry, OplogIndex, OplogPayload,
};
use golem_common::model::regions::{DeletedRegions, OplogRegion};
use golem_common::model::retry_policy::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_common::model::tool::{
    CompiledToolBinding, ConfigKeyScope, SecretKeyScope, ToolBindingOwner, ToolFilesystemAccess,
    ToolName, ToolProvisionConfig, ToolSource,
};
use golem_common::model::{
    AgentInvocation, AgentInvocationResult, InvocationId, OwnedAgentId, Timestamp,
};
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::tool::{CommandTree, Tool};
use golem_common::schema::{
    FromSchema, IntoSchema, IntoTypedSchemaValue, SchemaGraph, SecretValuePayload,
    TypedSchemaValue, try_into_schema_graph,
};
use golem_common::serialization::serialize;
use golem_common::{agent_key, data_value, widen_infallible};
use golem_schema::schema::wit::{
    PermissionCardHandleRep, PermissionCardResolver, decode_value, decode_value_with, encode_graph,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::component::Component;
use golem_service_base::replayable_stream::ReplayableStream;
use golem_test_framework::dsl::{CALL_TIMEOUT, GATE_TIMEOUT, TestDsl, within};
use golem_worker_executor::durable_host::{
    DurableWorkerCtx, DurableWorkerCtxView, TestEntityBoundaryClaim, TestReplayEvent,
};
use golem_worker_executor::preview2::golem::agent::host::{
    ConfigValueError, Host as AgentHost, HostWithStore as AgentHostWithStore,
};
use golem_worker_executor::preview2::golem::permissions::types::WalletCard;
use golem_worker_executor::preview2::golem::permissions::{derive, revoke, types, wallet};
use golem_worker_executor::preview2::golem_api_1_x::host::Host as GolemApiHost;
use golem_worker_executor::preview2::golem_api_1_x::retry::Host as RetryHost;
use golem_worker_executor::services::HasComponentService;
use golem_worker_executor::services::active_agents::ActiveAgent;
use golem_worker_executor::services::card::{
    CardRevokeResult, CardService, CardState, RuntimeCardCreation,
};
use golem_worker_executor::services::oplog::{CommitLevel, TEST_READ};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor::worker::entity_slot::EntitySlot;
use golem_worker_executor::worker::invocation::{
    InvokeResult, invoke_observed_and_traced, lower_invocation,
};
use golem_worker_executor::worker::owner_lane::{
    EntityCallMode, OwnerInvocationId, OwnerInvocationRegistration, OwnerLane,
};
use golem_worker_executor::workerctx::{
    EntityInvocationManagement, InvocationManagement, WorkerCtx,
};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    ComponentServiceOutage, EmulatedWorkerService, ExecutorTest, FetchGate, LastUniqueId,
    PrecompiledComponent, TestCardService, TestContext, TestExecutorOverrides, TestWorkerCtx,
    TestWorkerExecutor, WorkerExecutorTestDependencies, WorkerServiceOptions, registry_test_card,
    start, start_with_overrides,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;
use wasmtime::component::{HasSelf, Instance, Resource};
use wasmtime::{Store, StoreMemory};
use wasmtime_wasi::p2::bindings::filesystem::preopens::Host as PreopensHost;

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
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// Bounds each wait of the caller-cancellation phase of the transient entity Store test.
const CANCEL_WINDOW: Duration = Duration::from_secs(5);

struct FailingCheckCardService {
    fail_checks: Arc<AtomicBool>,
}

#[async_trait]
impl CardService for FailingCheckCardService {
    async fn record_revoked_cards(&self, card_ids: &[CardId]) {
        TestCardService.record_revoked_cards(card_ids).await;
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        TestCardService.create_runtime_card(card, provenance).await
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        if self.fail_checks.load(Ordering::SeqCst) {
            Err(WorkerExecutorError::runtime(
                "synthetic card authority failure",
            ))
        } else {
            TestCardService.check_cards(card_ids).await
        }
    }
}

/// A card service that revokes cards: a revoked card is reported revoked by every later check.
#[derive(Default)]
struct RevokingCardService {
    revoked: std::sync::Mutex<std::collections::HashSet<CardId>>,
}

#[async_trait]
impl CardService for RevokingCardService {
    async fn record_revoked_cards(&self, card_ids: &[CardId]) {
        TestCardService.record_revoked_cards(card_ids).await;
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        TestCardService.create_runtime_card(card, provenance).await
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        let revoked = self.revoked.lock().unwrap().clone();
        let mut states = TestCardService.check_cards(card_ids).await?;
        for (card_id, state) in states.iter_mut() {
            if revoked.contains(card_id) {
                *state = CardState::Revoked;
            }
        }
        Ok(states)
    }

    async fn revoke_card(&self, card_id: CardId) -> Result<CardRevokeResult, WorkerExecutorError> {
        self.revoked.lock().unwrap().insert(card_id);
        Ok(CardRevokeResult::Revoked(vec![card_id]))
    }

    async fn live_ancestor_ids_including_self(
        &self,
        card: &StoredCard,
    ) -> Result<Vec<CardId>, WorkerExecutorError> {
        Ok(vec![card.card_id()])
    }
}

#[derive(Debug)]
struct CompletionSignal(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for CompletionSignal {
    fn drop(&mut self) {
        if let Some(completed) = self.0.take() {
            let _ = completed.send(());
        }
    }
}

pub(crate) async fn owner_component_metadata(
    active_agent: &ActiveAgent<TestWorkerCtx>,
    component_id: ComponentId,
    component_revision: ComponentRevision,
) -> Result<Arc<Component>, WorkerExecutorError> {
    active_agent
        .primary()
        .component_service()
        .get_metadata(component_id, Some(component_revision))
        .await
        .map(Arc::new)
}

/// A started owner agent: its key, its ID, its active runtime group, the metadata of its
/// component revision and the caller that its entity calls record.
#[derive(Clone)]
struct EntityOwner {
    agent: ParsedAgentKey,
    id: OwnedAgentId,
    active: Arc<ActiveAgent<TestWorkerCtx>>,
    metadata: Arc<Component>,
    caller: Caller,
}

impl EntityOwner {
    /// Starts `agent`, completes one `warm_up` call on it so that it is active, and reads the
    /// metadata of `component`.
    async fn start(
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        agent: ParsedAgentKey,
        warm_up: &str,
    ) -> anyhow::Result<Self> {
        let id = executor.start_agent(&component.id, agent.clone()).await?;
        executor
            .invoke_and_await_agent(component, &agent, warm_up, data_value!())
            .await?;
        let active = executor
            .active_agent(&id)
            .await
            .expect("owner must be active");
        let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
        let caller = callers::agent(id.agent_id, agent.agent_type.clone());
        Ok(Self {
            agent,
            id,
            active,
            metadata,
            caller,
        })
    }

    /// The scope of the entity call that starts at `start` beneath `parent`, called by the
    /// owner, with the stream-session and idempotency IDs `ids`.
    fn scope(
        &self,
        entity: &AgentEntity,
        start: OplogIndex,
        parent: OplogIndex,
        activation: Arc<EntityActivation>,
        mode: InvocationExecutionMode,
        ids: (u128, u128),
    ) -> EntityInvocationScope {
        EntityInvocationScope::new(
            EntityInvocationId::new(
                OwnedAgentEntityId {
                    owner: self.id.clone(),
                    entity: entity.clone(),
                },
                start,
            )
            .unwrap(),
            parent,
            activation,
            self.caller.immediate.clone(),
            mode,
            InvocationId(Uuid::from_u128(ids.0)),
            false,
            InvocationId(Uuid::from_u128(ids.1)),
        )
        .unwrap()
    }
}

/// The IDs of a live entity scope.
const LIVE_IDS: (u128, u128) = (1, 2);
/// The IDs of a completed-replay entity scope.
const REPLAY_IDS: (u128, u128) = (3, 4);

/// Installs a replay generation of the owner whose replay starts at the invocation recorded at
/// `invocation_start`: the history before it is deleted, and so is `dropped_tail`, the recorded
/// tail of an entity body that the replay has to repair.
async fn install_replay(
    owner: &EntityOwner,
    invocation_start: OplogIndex,
    dropped_tail: Option<RangeInclusive<OplogIndex>>,
) -> anyhow::Result<()> {
    let mut regions = vec![OplogRegion::from_index_range(
        OplogIndex::INITIAL.next()..=invocation_start.previous(),
    )];
    regions.extend(dropped_tail.map(OplogRegion::from_index_range));
    owner
        .active
        .execution()
        .install_replay_generation(DeletedRegions::from_regions(regions), None)
        .await?;
    Ok(())
}

/// The primary lane permit and the claimed entity boundary of a replayed invocation.
struct ReplayClaim {
    active: Arc<ActiveAgent<TestWorkerCtx>>,
    primary: OwnerInvocationRegistration,
    claim: TestEntityBoundaryClaim,
}

impl ReplayClaim {
    /// Settles the claimed entity boundary, then releases the primary lane.
    async fn settle(self) -> anyhow::Result<()> {
        self.active
            .execution()
            .test_settle_entity_boundary(self.claim)
            .await?;
        drop(self.primary);
        Ok(())
    }
}

/// Enters the primary lane for the invocation recorded at `invocation_start`, replays its
/// `AgentInvocationStarted`, and claims its entity boundary, which must start at
/// `expected_entity_start`.
async fn claim_replay(
    owner: &EntityOwner,
    invocation_start: OplogIndex,
    expected_entity_start: OplogIndex,
) -> anyhow::Result<ReplayClaim> {
    let execution = owner.active.execution();
    let primary = execution.lane().enter_primary(invocation_start)?;
    execution
        .test_replay_invocation_started(invocation_start)
        .await?;
    let claim = execution
        .test_claim_entity_boundary(invocation_start)
        .await?;
    assert_eq!(claim.start_idx(), expected_entity_start);
    Ok(ReplayClaim {
        active: owner.active.clone(),
        primary,
        claim,
    })
}

/// The current tip of the owner oplog and the entries after `after` up to it.
async fn owner_entries(
    owner: &EntityOwner,
    after: OplogIndex,
) -> (OplogIndex, BTreeMap<OplogIndex, OplogEntry>) {
    let oplog = owner.active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    let entries = oplog
        .read_exact(TEST_READ, after.next(), u64::from(tip) - u64::from(after))
        .await
        .unwrap();
    (tip, entries)
}

/// The index of the first `Start` of `function_name` in `entries`.
fn start_of(
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    function_name: HostFunctionName,
) -> Option<OplogIndex> {
    entries.iter().find_map(|(index, entry)| match entry {
        OplogEntry::Start {
            function_name: name,
            ..
        } if *name == function_name => Some(*index),
        _ => None,
    })
}

/// The index of the first `End` of the call started at `start` in `entries`.
fn end_of(entries: &BTreeMap<OplogIndex, OplogEntry>, start: OplogIndex) -> Option<OplogIndex> {
    entries.iter().find_map(|(index, entry)| match entry {
        OplogEntry::End { start_index, .. } if *start_index == start => Some(*index),
        _ => None,
    })
}

/// The initial revision of the agent secret `id` at `path` in `environment_id`, holding `value`.
fn owner_secret(
    environment_id: EnvironmentId,
    id: AgentSecretId,
    path: CanonicalAgentSecretPath,
    value: impl IntoSchema,
) -> anyhow::Result<AgentSecret> {
    let (secret_type, secret_value) = value.into_typed_schema_value()?.into_parts();
    Ok(AgentSecret {
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        id,
        environment_id,
        path,
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value: Some(secret_value),
    })
}

/// The agent config that the owner components of the config tests declare.
fn owner_config_entries() -> Vec<AgentConfigEntryDto> {
    vec![
        AgentConfigEntryDto {
            path: vec!["foo".to_string()],
            value: serde_json::json!(7).into(),
        },
        AgentConfigEntryDto {
            path: vec!["bar".to_string()],
            value: serde_json::json!("owner-config").into(),
        },
        AgentConfigEntryDto {
            path: vec!["nested".to_string(), "a".to_string()],
            value: serde_json::json!(true).into(),
        },
        AgentConfigEntryDto {
            path: vec!["nested".to_string(), "b".to_string()],
            value: serde_json::json!([1, 2]).into(),
        },
    ]
}

/// The change of the owner authority that one cross-Store wallet test makes.
#[derive(Clone, Copy, Debug)]
enum WalletChange {
    /// Installs a card whose upper bound excludes the target config key.
    Restriction,
    /// Installs a card that grants the target config key.
    Grant,
    /// Transfers a card that grants the target config key to another agent.
    Transfer,
    /// Installs a card while an active scope restricts the target config key.
    SiblingScope,
}

impl WalletChange {
    fn is_transfer(self) -> bool {
        matches!(self, WalletChange::Transfer)
    }

    fn is_restriction(self) -> bool {
        matches!(self, WalletChange::Restriction)
    }

    fn is_sibling_scope(self) -> bool {
        matches!(self, WalletChange::SiblingScope)
    }

    /// Whether the change installs its card on the owner, instead of transferring it away.
    fn installs_card(self) -> bool {
        matches!(
            self,
            WalletChange::Restriction | WalletChange::Grant | WalletChange::SiblingScope
        )
    }

    /// Whether the initial permissions of the owner grant the target config key.
    fn initially_grants_target(self) -> bool {
        matches!(self, WalletChange::Restriction | WalletChange::SiblingScope)
    }

    /// Whether the changed card itself grants the target config key.
    fn card_grants_target(self) -> bool {
        matches!(self, WalletChange::Grant | WalletChange::Transfer)
    }

    /// Whether the owner authority allows the target config key before the change.
    fn target_allowed_before(self) -> bool {
        matches!(self, WalletChange::Restriction | WalletChange::Transfer)
    }

    /// Whether the owner authority allows the target config key after the change.
    fn target_allowed_after(self) -> bool {
        matches!(self, WalletChange::Grant | WalletChange::SiblingScope)
    }
}

#[test]
#[timeout("120s")]
async fn gol838_derivation_pairs_wallet_with_live_or_historical_namespace(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .update_agent_provision_config("RpcCounter", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Config(_)));
            grants
                .push(parse_polymorphic_permission("config(?agent) @ * : read : target").unwrap());
            // The test derives scope and wallet cards through the host bindings.
            grants.push(parse_polymorphic_permission("card(*) @ * : derive : *").unwrap());
        })
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("RpcCounter", "derivation-namespace"),
        "get_value",
    )
    .await?;
    let active = &owner.active;
    let canonical = owner.metadata.clone();
    let mut pinned = (*canonical).clone();
    pinned.application_name = ApplicationName("old-app".into());
    pinned.environment_name = EnvironmentName("old-env".into());
    assert_ne!(canonical.application_name, pinned.application_name);
    assert_ne!(canonical.environment_name, pinned.environment_name);
    let grant = |metadata: &Component| types::PatternGrant {
        class: "config".into(),
        owner: format!(
            "{}/{}/{}/{}/{}",
            metadata.account_email,
            metadata.application_name,
            metadata.environment_name,
            metadata.component_name,
            owner.id.agent_id
        ),
        recipient: "*".into(),
        verb: "read".into(),
        resource_id: "target".into(),
    };
    let canonical_grant = grant(&canonical);
    let pinned_grant = grant(&pinned);
    let pinned = Arc::new(pinned);
    let entity = AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("namespace").unwrap());
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        ToolMiddlewareName::try_from("namespace").unwrap(),
    ));
    // Deliberately distinct dispatch metadata models a retained entity pin. These synthetic
    // scopes test namespace selection only; genuine reconstruction is covered separately.
    let wallet_cards = active.primary().get_wallet_cards().await?;
    let mut live_initializer_calls = Vec::new();
    let mut live_decisions = Vec::new();
    for historical in [false, true] {
        let parent_start = stage_invocation_started(active).await?;
        let parent_id = OwnerInvocationId::Agent(parent_start);
        let parent = active.execution().lane().enter_primary(parent_start)?;
        let (mode, ids) = if historical {
            (InvocationExecutionMode::ReplayingCompleted, REPLAY_IDS)
        } else {
            (InvocationExecutionMode::Live, LIVE_IDS)
        };
        let scope = owner
            .scope(
                &entity,
                parent_start.next(),
                parent_start,
                activation.clone(),
                mode,
                ids,
            )
            .with_authority_wallet(wallet_cards.clone());
        stage_entity_boundary(active, &scope).await?;
        let claim = if historical {
            // Instantiating the entity Store runs the core initializer, whose calls come first.
            // The body then reads its wallet once. Each of its two scope derivations records its
            // authorization decision and then checks the liveness of every wallet parent, and
            // the refused wallet derivation records its decision. The test makes the wallet read
            // and the derivations from host code, not from guest imports, so none of their calls
            // records an invocation id or takes an ordinal. The initializer calls and the
            // decisions are copied from the live body, which decided on the same wallet cards.
            for (ordinal, call) in (0u64..).zip(&live_initializer_calls) {
                record_entity_call(active, parent_start.next(), Some(ordinal), call).await?;
            }
            record_entity_self_wallet(active, parent_start.next(), &wallet_cards).await?;
            let mut decisions = live_decisions.iter();
            for _ in 0..2 {
                let decision = decisions.next().expect("a live scope-derivation decision");
                record_entity_call(active, parent_start.next(), None, decision).await?;
                for card in &wallet_cards {
                    record_live_card_liveness(active, parent_start.next(), None, card).await?;
                }
            }
            let decision = decisions.next().expect("a live wallet-derivation decision");
            record_entity_call(active, parent_start.next(), None, decision).await?;
            finish_entity_boundary(active, parent_start.next()).await?;
            active
                .execution()
                .commit(CommitLevel::Always)
                .await
                .unwrap();
            install_replay(&owner, parent_start, None).await?;
            // The primary lane permit of this pass is already held, so the claim is made here
            // instead of with `claim_replay`.
            active
                .execution()
                .test_replay_invocation_started(parent_start)
                .await?;
            let claim = active
                .execution()
                .test_claim_entity_boundary(parent_start)
                .await?;
            assert_eq!(claim.start_idx(), parent_start.next());
            Some(claim)
        } else {
            None
        };
        let expected = if historical {
            pinned_grant.clone()
        } else {
            canonical_grant.clone()
        };
        let unexpected = if historical {
            canonical_grant.clone()
        } else {
            pinned_grant.clone()
        };
        let body = active.start_entity_invocation(
            parent_id.clone(),
            callers::anonymous(),
            scope,
            Some(pinned.clone()),
            EntityCallMode::Synchronous,
            move |_, store| {
                Box::pin(async move {
                    let parents = self_wallet(store).await?;
                    let borrowed = || {
                        parents
                            .iter()
                            .map(|p| Resource::new_borrow(wallet_card_handle(p).rep()))
                            .collect()
                    };
                    let scope = derive_scope(store, borrowed(), expected.clone()).await?;
                    assert!(
                        scope.is_ok(),
                        "expected namespace scope: historical={historical}, {scope:?}"
                    );
                    let wrong = derive_scope(store, borrowed(), unexpected.clone()).await?;
                    assert!(
                        matches!(wrong, Err(types::PermissionError::LowerBoundTooBroad(_))),
                        "other namespace scope must be refused: historical={historical}, {wrong:?}"
                    );
                    // A wrong namespace must be refused before persistent creation. Replay returns
                    // the recorded refusal.
                    let wrong = derive_from_wallet(store, unexpected).await?;
                    assert!(
                        matches!(wrong, Err(types::PermissionError::LowerBoundTooBroad(_))),
                        "other namespace wallet must be refused: historical={historical}, {wrong:?}"
                    );
                    if !historical {
                        let derived = derive_from_wallet(store, expected).await?;
                        assert!(
                            derived.is_ok(),
                            "live canonical wallet derivation: {derived:?}"
                        );
                    }
                    Ok(())
                })
            },
            std::future::ready,
        )?;
        body.await_result(&parent_id).await?;
        if let Some(claim) = claim {
            active
                .execution()
                .test_settle_entity_boundary(claim)
                .await?;
        } else {
            finish_entity_boundary(active, parent_start.next()).await?;
            let live_calls = recorded_entity_calls(active, parent_start.next()).await;
            live_initializer_calls = live_calls
                .iter()
                .take_while(|call| call.0 != HostFunctionName::GolemPermissionsSelfWallet)
                .cloned()
                .collect();
            live_decisions = live_calls
                .into_iter()
                .filter(|call| {
                    matches!(
                        call.0,
                        HostFunctionName::GolemPermissionsDeriveScopeDecision
                            | HostFunctionName::GolemPermissionsDeriveFromWalletDecision
                    )
                })
                .collect();
        }
        drop(parent);
        settle_staged_invocation(active, parent_start).await?;
    }
    Ok(())
}

/// A completed durable call of an entity body: its function, function type, request and
/// response.
type RecordedEntityCall = (
    HostFunctionName,
    DurableFunctionType,
    Option<OplogPayload<HostRequest>>,
    Option<OplogPayload<HostResponse>>,
    Option<String>,
);

/// The completed calls that the entity body started at `entity_start` recorded, in oplog order.
async fn recorded_entity_calls(
    active: &ActiveAgent<TestWorkerCtx>,
    entity_start: OplogIndex,
) -> Vec<RecordedEntityCall> {
    let oplog = active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    let entries = oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap();
    entries
        .iter()
        .filter_map(|(index, entry)| match entry {
            OplogEntry::Start {
                parent_start_index: Some(parent),
                function_name,
                durable_function_type,
                request,
                denial,
                ..
            } if *parent == entity_start => {
                let response =
                    entries
                        .range(index.next()..)
                        .find_map(|(_, entry)| match entry {
                            OplogEntry::End {
                                start_index,
                                response,
                                ..
                            } if start_index == index => Some(response.clone()),
                            _ => None,
                        })?;
                Some((
                    function_name.clone(),
                    durable_function_type.clone(),
                    request.clone(),
                    response,
                    denial.clone(),
                ))
            }
            _ => None,
        })
        .collect()
}

/// Records `call` again as the `ordinal`-th durable call of the entity body started at
/// `entity_start`, or as a call without an invocation id for `None`.
async fn record_entity_call(
    active: &ActiveAgent<TestWorkerCtx>,
    entity_start: OplogIndex,
    ordinal: Option<u64>,
    call: &RecordedEntityCall,
) -> Result<(), WorkerExecutorError> {
    let (function_name, durable_function_type, request, response, denial) = call.clone();
    let oplog = active.execution().oplog();
    let start_index = oplog
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(entity_start),
            function_name,
            invocation_id: ordinal.map(|ordinal| DurableInvocationId::new(entity_start, ordinal)),
            observational_owner: None,
            request,
            durable_function_type,
            span_started: None,
            denial,
            creation_record: None,
            tool_contract: None,
        })
        .await?;
    oplog
        .add(OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index,
            response,
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        })
        .await?;
    Ok(())
}

/// Reads an undeclared optional key: success is exactly None, not a resolver error mistaken for
/// a denial. Both keys use the real config host authorization boundary.
async fn authority_config_read(
    ctx: &mut DurableWorkerCtx<TestWorkerCtx>,
    key: &str,
) -> Result<bool, WorkerExecutorError> {
    let expected_graph = try_into_schema_graph::<Option<i32>>().map_err(anyhow::Error::from)?;
    let expected = encode_graph(&expected_graph).map_err(anyhow::Error::from)?;
    match AgentHost::get_config_value(ctx, vec![key.to_string()], expected).await? {
        Ok(value) => {
            assert_eq!(decode_value(&value).unwrap(), None::<i32>.to_value());
            Ok(true)
        }
        Err(ConfigValueError::PermissionDenied) => Ok(false),
    }
}

async fn observed_wallet(store: &mut Store<TestWorkerCtx>) -> anyhow::Result<(Vec<CardId>, u64)> {
    let mut ids = Vec::new();
    for handle in self_wallet(store).await? {
        let handle = into_wallet_card_handle(handle);
        let id = handle_card_id(store, &handle).await?;
        ids.push(CardId(golem_schema::model::CardId::from(id).uuid));
        PermissionCardResolver::drop_permission_card_handle(
            store.data_mut().durable_ctx_mut(),
            handle,
        );
    }
    Ok((ids, self_version(store).await?.generation))
}

async fn cross_store_wallet_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    change: WalletChange,
    cancel_consumer: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // Only delivery is stubbed. Source authorization, membership removal, durable intent,
    // confirmation, and the sibling's later authorization use the production paths.
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_worker_service(&worker_service),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .update_agent_provision_config("RpcCounter", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Config(_)));
            grants
                .push(parse_polymorphic_permission("config(?agent) @ * : read : control").unwrap());
            if change.initially_grants_target() {
                grants.push(
                    parse_polymorphic_permission("config(?agent) @ * : read : target").unwrap(),
                );
            }
            if change.is_transfer() {
                // The transfer installs the source card into the target agent.
                grants.push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
            }
        })
        .store()
        .await?;
    let agent = agent_key!("RpcCounter", format!("cross-store-{change:?}"));
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "get_value", data_value!())
        .await?;
    // A card transfer installs the card on an agent that exists.
    let transfer_target = if change.is_transfer() {
        Some(
            executor
                .start_agent(&component.id, agent_key!("RpcCounter", "card-recipient"))
                .await?
                .agent_id,
        )
    } else {
        None
    };
    // The recipient starts before the owner is looked up, so `EntityOwner::start` is not used.
    let active = executor.active_agent(&worker_id).await.unwrap();
    let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
    let owner = EntityOwner {
        caller: callers::agent(worker_id.agent_id, agent.agent_type.clone()),
        agent,
        id: worker_id.clone(),
        active: active.clone(),
        metadata: metadata.clone(),
    };
    let grant = parse_permission_fields("config", "*/*/*/*/*", "*", "read", "target").unwrap();
    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: if change.card_grants_target() {
            vec![grant.clone()]
        } else {
            Vec::new()
        },
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: if change.is_restriction() {
            vec![grant.clone()]
        } else {
            Vec::new()
        },
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    TestCardService
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: context.default_environment_id,
                agent_id: worker_id.agent_id,
                invocation_key: InvocationId(Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    if change.is_transfer() {
        executor
            .queue_card_install(&worker_id.agent_id, card.clone())
            .await?;
    }
    // Read the wallet before either entity starts. Never ask the primary to serve a wallet
    // query while an entity is executing.
    let wallet = active.primary().get_wallet_cards().await?;
    let root = CardId::new();
    let inherited = change.is_sibling_scope().then(|| ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![root],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: vec![grant],
        expires_at: None,
    });
    let parent_start = active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let parent = active.execution().lane().enter_primary(parent_start)?;
    let entity =
        AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("wallet-observer").unwrap());
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        ToolMiddlewareName::try_from("wallet-observer").unwrap(),
    ));
    let observer_scope = owner
        .scope(
            &entity,
            parent_start.next(),
            parent_start,
            activation.clone(),
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(wallet.clone())
        .with_invocation_scope_card(inherited);
    let changed_card_id = card.card_id();
    let (primed, primed_rx) = tokio::sync::oneshot::channel();
    let (observe, observe_rx) = tokio::sync::oneshot::channel();
    let observer = active.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        observer_scope,
        Some(metadata.clone()),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let (before_ids, before_generation) = observed_wallet(store).await?;
                assert_eq!(before_ids.contains(&changed_card_id), change.is_transfer());
                let before =
                    authority_config_read(store.data_mut().durable_ctx_mut(), "target").await?;
                assert_eq!(before, change.target_allowed_before());
                assert!(
                    authority_config_read(store.data_mut().durable_ctx_mut(), "control").await?,
                    "the independent grant must allow"
                );
                primed.send(()).unwrap();
                observe_rx.await.unwrap();
                // This is the same Store, after the other Store has consumed the change completely.
                let after =
                    authority_config_read(store.data_mut().durable_ctx_mut(), "target").await?;
                let control =
                    authority_config_read(store.data_mut().durable_ctx_mut(), "control").await?;
                let (after_ids, after_generation) = observed_wallet(store).await?;
                assert_eq!(after_ids.contains(&changed_card_id), !change.is_transfer());
                assert_eq!(after_generation, before_generation + 1);
                Ok((after, control))
            })
        },
        std::future::ready,
    )?;
    primed_rx.await?;
    let tracked_before = executor.active_agents().tracked_card_ids().await;
    if change.is_sibling_scope() {
        assert!(
            tracked_before.contains(&root),
            "the active observer's root must first be registered"
        );
    }
    if change.installs_card() {
        executor
            .queue_card_install(&worker_id.agent_id, card.clone())
            .await?;
    }
    let consumer_scope = owner
        .scope(
            &entity,
            parent_start.next().next(),
            parent_start,
            activation,
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(wallet);
    let card_id = card.card_id();
    let commit_gate =
        cancel_consumer.then(|| executor.gate_next_wallet_install_commit(&worker_id.agent_id));
    let consumer = active.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        consumer_scope,
        Some(metadata),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                if change.is_transfer() {
                    let mut source = None;
                    for handle in self_wallet(store).await? {
                        let handle = into_wallet_card_handle(handle);
                        let id = handle_card_id(store, &handle).await?;
                        if golem_schema::model::CardId::from(id).uuid == card_id.0 {
                            source = Some(handle);
                        }
                    }
                    let result = install_card(
                        store,
                        source.expect("source is in the wallet"),
                        types::Holder::Agent(golem_component_host::agent::encode_agent_id(
                            transfer_target.expect("a transfer has a started target"),
                        )),
                    )
                    .await?;
                    assert!(result.is_ok(), "source transfer must complete: {result:?}");
                } else {
                    self_version(store).await?;
                }
                // A positive control in the consumer also proves it reached the new surface.
                assert!(
                    authority_config_read(store.data_mut().durable_ctx_mut(), "control").await?
                );
                let expected = change.target_allowed_after();
                assert_eq!(
                    authority_config_read(store.data_mut().durable_ctx_mut(), "target").await?,
                    expected,
                    "the consumer must observe its own completed change"
                );
                Ok(())
            })
        },
        std::future::ready,
    )?;
    if let Some((committed, release)) = commit_gate {
        committed.await?;
        assert!(
            executor
                .active_agents()
                .tracked_card_ids()
                .await
                .contains(&card_id),
            "the committed candidate must remain routed before wallet publication"
        );
        consumer.abort_handle().abort();
        assert!(
            consumer.await_result(&parent_id).await.is_err(),
            "the producer must not return successfully"
        );
        assert!(
            executor
                .active_agents()
                .tracked_card_ids()
                .await
                .contains(&card_id),
            "producer cancellation must not drop the accepted transaction's candidate interest"
        );
        release.send(()).unwrap();
    } else {
        consumer.await_result(&parent_id).await?;
    }
    let oplog = active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    let entries = oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap();
    if change.is_transfer() {
        assert!(
            entries.values().any(|entry| matches!(entry,
            OplogEntry::CardTransferStarted { card_id: id, .. } if *id == card_id)),
            "source membership removal must have a durable transfer intent"
        );
        assert!(
            entries.values().any(|entry| matches!(entry,
            OplogEntry::CardTransferConfirmed { source_card_id, .. } if *source_card_id == card_id)),
            "the source transfer must be confirmed before the observer resumes"
        );
    } else {
        assert!(
            entries.values().any(|entry| matches!(entry,
            OplogEntry::CardInstalled { card, .. } if card.card_id() == card_id)),
            "the consumer must record installation before the observer resumes"
        );
    }
    let tracked_after = executor.active_agents().tracked_card_ids().await;
    if change.is_sibling_scope() {
        // Use the real owner-interest router, not a direct queue call that bypasses the bug.
        executor.active_agents().notify_revoked_cards(&[root]).await;
    }
    observe.send(()).unwrap();
    let (after, control) = observer.await_result(&parent_id).await?;
    drop(parent);
    assert!(
        control,
        "an unrelated config grant must survive every change"
    );
    if change.is_sibling_scope() {
        assert!(
            tracked_after.contains(&root),
            "a sibling refresh erased an active restrictive scope root; after routed revocation target allowed={after}"
        );
    }
    assert_eq!(
        after,
        change.target_allowed_after(),
        "the existing observer Store must authorize from the changed owner authority ({change:?})"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn gol838_upper_negative_install_reaches_existing_entity_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    cross_store_wallet_change(
        last_unique_id,
        deps,
        component,
        WalletChange::Restriction,
        false,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn gol838_lower_grant_install_reaches_existing_entity_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    cross_store_wallet_change(last_unique_id, deps, component, WalletChange::Grant, false).await
}

#[test]
#[timeout("120s")]
async fn gol838_concrete_source_transfer_removes_existing_entity_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    cross_store_wallet_change(
        last_unique_id,
        deps,
        component,
        WalletChange::Transfer,
        false,
    )
    .await
}

/// Two tasks of one invocation install the same concrete wallet card through two handles. The
/// first install's transfer `End` is held until the second install has run: the second decision
/// runs after the first transfer started and removed the card from the wallet, so it does not
/// see the card in the wallet. The first transfer's record refuses the second transfer, so
/// exactly one transfer starts and is confirmed, and the other install is refused.
#[test]
#[timeout("120s")]
async fn concurrent_installs_of_one_wallet_card_transfer_it_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_worker_service(&worker_service),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .update_agent_provision_config("RpcCounter", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("RpcCounter", "concurrent-installs");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "get_value", data_value!())
        .await?;
    let target = executor
        .start_agent(&component.id, agent_key!("RpcCounter", "card-recipient"))
        .await?
        .agent_id;
    let active = executor.active_agent(&worker_id).await.unwrap();
    let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
    let owner = EntityOwner {
        caller: callers::agent(worker_id.agent_id, agent.agent_type.clone()),
        agent,
        id: worker_id.clone(),
        active: active.clone(),
        metadata: metadata.clone(),
    };
    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "target").unwrap(),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    TestCardService
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: context.default_environment_id,
                agent_id: worker_id.agent_id,
                invocation_key: InvocationId(Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    executor
        .queue_card_install(&worker_id.agent_id, card.clone())
        .await?;
    let wallet = active.primary().get_wallet_cards().await?;
    let card_id = card.card_id();
    assert!(
        wallet.iter().any(|card| card.card_id() == card_id),
        "the card must be in the wallet before the installs"
    );
    let parent_start = active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let parent = active.execution().lane().enter_primary(parent_start)?;
    let entity =
        AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("card-installer").unwrap());
    let scope = owner
        .scope(
            &entity,
            parent_start.next(),
            parent_start,
            Arc::new(middleware_activation(
                ExecutableTarget::new(component.id, component.revision),
                ToolMiddlewareName::try_from("card-installer").unwrap(),
            )),
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(wallet);
    let (transferred, release_transfer) = executor.gate_next_oplog_function_end(
        &worker_id.agent_id,
        HostFunctionName::GolemPermissionsInstallTransfer,
        false,
    );
    let installer = active.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        scope,
        Some(metadata),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let mut handles = Vec::new();
                for _ in 0..2 {
                    for handle in self_wallet(store).await? {
                        let handle = into_wallet_card_handle(handle);
                        let id = handle_card_id(store, &handle).await?;
                        if golem_schema::model::CardId::from(id).uuid == card_id.0 {
                            handles.push(handle);
                        } else {
                            PermissionCardResolver::drop_permission_card_handle(
                                store.data_mut().durable_ctx_mut(),
                                handle,
                            );
                        }
                    }
                }
                let [first, second]: [_; 2] = handles
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("each wallet read lists the card once"))?;
                let holder =
                    || types::Holder::Agent(golem_component_host::agent::encode_agent_id(target));
                let (first, second) = store
                    .run_concurrent(async move |accessor| {
                        let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
                        let install = |card| {
                            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as wallet::HostWithStore<
                                TestWorkerCtx,
                            >>::install_card(&accessor, card, holder())
                        };
                        let second = async {
                            transferred
                                .await
                                .expect("the first install's transfer reaches its End");
                            let second = install(second).await;
                            release_transfer.send(()).unwrap();
                            second
                        };
                        let (first, second) = futures::join!(install(first), second);
                        anyhow::Ok((first?, second?))
                    })
                    .await
                    .map_err(anyhow::Error::from)??;
                Ok((first, second))
            })
        },
        std::future::ready,
    )?;
    let (first, second) = installer.await_result(&parent_id).await?;
    drop(parent);
    let refused = match (first, second) {
        (Ok(()), Err(refused)) | (Err(refused), Ok(())) => refused,
        other => panic!("exactly one install must transfer the card: {other:?}"),
    };
    assert!(
        matches!(&refused, types::PermissionError::NotPermitted(message)
            if message.contains("no longer in the wallet")),
        "the other install must be refused because the card left the wallet: {refused:?}"
    );
    let oplog = active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    let entries = oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap();
    let started = entries
        .values()
        .filter(|entry| {
            matches!(entry,
            OplogEntry::CardTransferStarted { card_id: id, .. } if *id == card_id)
        })
        .count();
    let confirmed = entries
        .values()
        .filter(|entry| {
            matches!(entry,
            OplogEntry::CardTransferConfirmed { source_card_id, .. } if *source_card_id == card_id)
        })
        .count();
    assert_eq!(started, 1, "exactly one transfer of the card must start");
    assert_eq!(
        confirmed, 1,
        "exactly one transfer of the card must be confirmed"
    );
    let transfers = entries
        .values()
        .filter(|entry| {
            matches!(entry, OplogEntry::Start { function_name, .. }
            if *function_name == HostFunctionName::GolemPermissionsInstallTransfer)
        })
        .count();
    assert_eq!(transfers, 2, "both installs must reach their transfer call");
    assert!(
        !active
            .primary()
            .get_wallet_cards()
            .await?
            .iter()
            .any(|card| card.card_id() == card_id),
        "the transferred card must have left the wallet"
    );
    Ok(())
}

/// One task of an invocation installs a wallet card while another revokes it. The install's
/// decision sees the card in the wallet; its `End` is held until the revoke has completed and
/// removed the card from the wallet. The transfer then refuses the card, so no transfer starts.
#[test]
#[timeout("120s")]
async fn install_racing_a_revoke_of_one_wallet_card_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let card_service = Arc::new(RevokingCardService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let card_service = card_service.clone();
                move || card_service.clone() as Arc<dyn CardService>
            })),
            ..Default::default()
        }
        .with_worker_service(&worker_service),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .update_agent_provision_config("RpcCounter", |config| {
            let grants = &mut config.initial_permissions.lower_bound.positive;
            grants.push(parse_polymorphic_permission("card(*) @ * : install : *").unwrap());
            grants.push(parse_polymorphic_permission("card(*) @ * : revoke : *").unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("RpcCounter", "install-revoke-race");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "get_value", data_value!())
        .await?;
    let target = executor
        .start_agent(&component.id, agent_key!("RpcCounter", "card-recipient"))
        .await?
        .agent_id;
    let active = executor.active_agent(&worker_id).await.unwrap();
    let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
    let owner = EntityOwner {
        caller: callers::agent(worker_id.agent_id, agent.agent_type.clone()),
        agent,
        id: worker_id.clone(),
        active: active.clone(),
        metadata: metadata.clone(),
    };
    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "target").unwrap(),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });
    TestCardService
        .create_runtime_card(
            card.clone(),
            CardManagedByRuntimeDerived {
                environment_id: context.default_environment_id,
                agent_id: worker_id.agent_id,
                invocation_key: InvocationId(Uuid::new_v4()),
                oplog_index: OplogIndex::INITIAL,
            },
        )
        .await?;
    executor
        .queue_card_install(&worker_id.agent_id, card.clone())
        .await?;
    let wallet = active.primary().get_wallet_cards().await?;
    let card_id = card.card_id();
    assert!(
        wallet.iter().any(|card| card.card_id() == card_id),
        "the card must be in the wallet before the install"
    );
    let parent_start = active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let parent = active.execution().lane().enter_primary(parent_start)?;
    let entity =
        AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("card-installer").unwrap());
    let scope = owner
        .scope(
            &entity,
            parent_start.next(),
            parent_start,
            Arc::new(middleware_activation(
                ExecutableTarget::new(component.id, component.revision),
                ToolMiddlewareName::try_from("card-installer").unwrap(),
            )),
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(wallet);
    let (decided, release_decision) = executor.gate_next_oplog_function_end(
        &worker_id.agent_id,
        HostFunctionName::GolemPermissionsInstallDecision,
        false,
    );
    let installer = active.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        scope,
        Some(metadata),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let mut handles = Vec::new();
                for _ in 0..2 {
                    for handle in self_wallet(store).await? {
                        let handle = into_wallet_card_handle(handle);
                        let id = handle_card_id(store, &handle).await?;
                        if golem_schema::model::CardId::from(id).uuid == card_id.0 {
                            handles.push(handle);
                        } else {
                            PermissionCardResolver::drop_permission_card_handle(
                                store.data_mut().durable_ctx_mut(),
                                handle,
                            );
                        }
                    }
                }
                let [installed, revoked]: [_; 2] = handles
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("each wallet read lists the card once"))?;
                let (installed, revoked) = store
                    .run_concurrent(async move |accessor| {
                        let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
                        let install = <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as wallet::HostWithStore<
                            TestWorkerCtx,
                        >>::install_card(
                            &accessor, installed, types::Holder::Agent(golem_component_host::agent::encode_agent_id(target))
                        );
                        let revoke = async {
                            decided.await.expect("the install decision reaches its End");
                            let revoked = <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as revoke::HostWithStore<
                                TestWorkerCtx,
                            >>::revoke_card(&accessor, revoked)
                            .await;
                            release_decision.send(()).unwrap();
                            revoked
                        };
                        let (installed, revoked) = futures::join!(install, revoke);
                        anyhow::Ok((installed?, revoked?))
                    })
                    .await
                    .map_err(anyhow::Error::from)??;
                Ok((installed, revoked))
            })
        },
        std::future::ready,
    )?;
    let (installed, revoked) = installer.await_result(&parent_id).await?;
    drop(parent);
    assert!(
        matches!(revoked, Ok(1)),
        "the revoke must complete first: {revoked:?}"
    );
    assert!(
        matches!(&installed, Err(types::PermissionError::NotPermitted(message))
            if message.contains("no longer in the wallet")),
        "the install must be refused because the card left the wallet: {installed:?}"
    );
    let oplog = active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    let entries = oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap();
    assert!(
        !entries.values().any(|entry| matches!(entry,
            OplogEntry::CardTransferStarted { card_id: id, .. } if *id == card_id)),
        "no transfer of the revoked card may start"
    );
    assert!(
        entries.values().any(|entry| matches!(entry,
            OplogEntry::CardRevokedCascade { revoked_card_ids, .. }
                if revoked_card_ids.contains(&card_id))),
        "the revoke must record its cascade"
    );
    let transfers = entries
        .values()
        .filter(|entry| {
            matches!(entry, OplogEntry::Start { function_name, .. }
            if *function_name == HostFunctionName::GolemPermissionsInstallTransfer)
        })
        .count();
    assert_eq!(transfers, 1, "the install must reach its transfer call");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn gol838_sibling_refresh_preserves_active_scope_revocation_routing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    cross_store_wallet_change(
        last_unique_id,
        deps,
        component,
        WalletChange::SiblingScope,
        false,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn gol838_committed_grant_survives_producer_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    cross_store_wallet_change(last_unique_id, deps, component, WalletChange::Grant, true).await
}

#[test]
#[timeout("120s")]
async fn gol838_retained_replay_preparation_is_helped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    retained_replay_preparation_case(last_unique_id, deps, fixture, false, false).await
}

#[test]
#[timeout("120s")]
async fn gol838_retained_replay_preparation_fails_closed_on_fetch_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    retained_replay_preparation_case(last_unique_id, deps, fixture, true, false).await
}

#[test]
#[timeout("120s")]
async fn gol838_retained_replay_preparation_fails_closed_on_refused_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    retained_replay_preparation_case(last_unique_id, deps, fixture, false, true).await
}

/// Starts an owner whose bootstrap replays two component updates while a probe of its primary
/// context checks who prepares their metadata. `fail_fetch` fails the metadata fetch of the first
/// update; `refuse_admission` refuses the metadata admission of the replayed updates.
async fn retained_replay_preparation_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    fail_fetch: bool,
    refuse_admission: bool,
) -> anyhow::Result<()> {
    // The primary bootstrap context tests preparation ownership, not guest reconstruction.
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let agent = agent_key!("RpcCounter", "replay-preparation-help");
    let worker_id = executor.keyed_agent_id(context.default_environment_id, &agent)?;
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let (updated, updated_rx) = tokio::sync::oneshot::channel();
    let checked = executor.probe_next_primary_context(
        &worker_id.agent_id,
        move |ctx| Box::pin(async move {
            ctx.process_pending_replay_events().await?;
            let _ = entered.send(());
            let (first_target, target): (ComponentDto, ComponentDto) = updated_rx.await
                .map_err(|_| WorkerExecutorError::runtime("test update sender dropped"))?;
            let agent_type = ctx.parsed_agent_id().unwrap().agent_type;
            let expected_changed = ctx.require_component_metadata()?
                .metadata.agent_type_initial_permission_card(&agent_type)
                != target.metadata.agent_type_provision_configs.get(&agent_type)
                    .map(|config| &config.initial_permissions);
            let (_, historical_before, canonical_before, _) = ctx.test_replay_application_state();
            let fetches_before = outage.metadata_fetches().len();
            if refuse_admission {
                ctx.test_refuse_next_metadata_admission();
                let result = ctx.test_stage_replay_applications(vec![
                    TestReplayEvent::UpdateReplayed { new_revision: first_target.revision },
                    TestReplayEvent::UpdateReplayed { new_revision: target.revision },
                ]);
                assert!(matches!(result, Err(WorkerExecutorError::Interrupted { kind: InterruptKind::Jump })));
                let (applications, historical, canonical, current) = ctx.test_replay_application_state();
                assert!(applications.is_empty(), "a refused application must not be published");
                assert!(!current, "the transferred suffix requires reconstruction");
                assert_eq!(historical, historical_before);
                assert_eq!(canonical, canonical_before);
                assert_eq!(outage.metadata_fetches().len(), fetches_before, "refusal must not poll either preparation");
                return result;
            } else {
                let FetchGate { entered, release } = outage.gate_metadata(first_target.revision);
                ctx.test_stage_replay_applications(vec![
                    TestReplayEvent::UpdateReplayed { new_revision: first_target.revision },
                    TestReplayEvent::UpdateReplayed { new_revision: target.revision },
                ])?;
                {
                    let helping = ctx.process_pending_replay_events();
                    tokio::pin!(helping);
                    tokio::select! {
                        result = &mut helping => panic!("preparation escaped the metadata gate: {result:?}"),
                        result = entered => result.unwrap(),
                    }
                }
                let (applications, historical, canonical, _) = ctx.test_replay_application_state();
                assert_eq!(applications.len(), 2);
                assert_eq!(historical, historical_before, "dropping the helper must retain the unapplied prefix");
                assert_eq!(canonical, canonical_before);
                assert_eq!(&outage.metadata_fetches()[fetches_before..], &[first_target.revision],
                    "the later preparation must not overtake the held predecessor");
                if fail_fetch {
                    outage.begin(first_target.revision);
                }
                release.send(()).unwrap();
                let decision = authority_config_read(ctx, "control").await;
                if fail_fetch {
                    assert!(decision.is_err(), "a new config decision must not escape a failed prefix");
                    // The error is released before failure election; retirement follows it.
                    within(GATE_TIMEOUT, "the failed preparation to retire its owner wallet", async {
                        while ctx.test_replay_application_state().3 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("the failed preparation must retire its owner wallet");
                    assert!(!outage.metadata_fetches()[fetches_before..].contains(&target.revision),
                        "dependent preparation must not run past a failed predecessor");
                    return decision.map(|_| ());
                } else {
                    assert!(decision?);
                    let (applications, historical, canonical, current) = ctx.test_replay_application_state();
                    assert!(applications.is_empty());
                    assert_eq!(historical, historical_before + u64::from(expected_changed));
                    assert_eq!(canonical, canonical_before, "historical application must not overwrite the live wallet");
                    assert!(current);
                    assert_eq!(ctx.require_component_metadata()?.revision, target.revision);
                    assert_eq!(&outage.metadata_fetches()[fetches_before..],
                        &[first_target.revision, target.revision]);
                }
            }
            Ok(())
        }),
    );
    let startup_executor = executor.clone();
    let startup =
        tokio::spawn(async move { startup_executor.start_agent(&component.id, agent).await });
    within(GATE_TIMEOUT, "the primary probe to enter", entered_rx).await??;
    let first_target = executor
        .update_component(&component.id, &fixture.wasm_name)
        .await?;
    let target = executor
        .update_component(&component.id, &fixture.wasm_name)
        .await?;
    updated
        .send((first_target, target))
        .map_err(|_| anyhow::anyhow!("primary probe dropped"))?;
    let result = within(CALL_TIMEOUT, "the primary probe to finish", checked).await??;
    if fail_fetch || refuse_admission {
        assert!(
            result.is_err(),
            "poisoned bootstrap must propagate its failure"
        );
        executor.shutdown_and_wait_for_invocation_loops().await?;
        startup.abort();
        let _ = startup.await;
    } else {
        result?;
        within(GATE_TIMEOUT, "the owner startup to finish", startup).await???;
    }
    Ok(())
}

pub(crate) async fn initialize_entity(
    instance: &Instance,
    store: &mut Store<TestWorkerCtx>,
    parsed_agent_id: &ParsedAgentKey,
    caller: Caller,
) -> Result<(), WorkerExecutorError> {
    let metadata = store.data().require_component_metadata()?.metadata.clone();
    let init_key = InvocationId(Uuid::new_v4());
    store.data_mut().set_current_idempotency_key(init_key).await;
    store
        .data_mut()
        .set_current_invocation_context(InvocationContextStack::fresh())
        .await?;
    let init = AgentInvocation::AgentInitialization {
        ancestors: Default::default(),
        idempotency_key: init_key,
        input: parsed_agent_id.parameters.value().clone(),
        invocation_context: InvocationContextStack::fresh(),
        caller,
        parent_invocation: None,
    };
    let lowered = lower_invocation(
        init.clone(),
        &metadata,
        &ResolvedOwnerContext::Agent(Box::new(parsed_agent_id.clone())),
        None,
    )?;
    let result = invoke_observed_and_traced(lowered, store, instance, None, None).await?;
    match result {
        InvokeResult::Succeeded { result, .. }
            if matches!(*result, AgentInvocationResult::AgentInitialization) =>
        {
            Ok(())
        }
        result => Err(WorkerExecutorError::runtime(format!(
            "entity initialization did not succeed: {result:?}"
        ))),
    }
}

pub(crate) async fn invoke_entity_method(
    instance: &Instance,
    store: &mut Store<TestWorkerCtx>,
    parsed_agent_id: &ParsedAgentKey,
    caller: Caller,
    method_name: &str,
    input: SchemaValue,
) -> Result<AgentInvocationResult, WorkerExecutorError> {
    let metadata = store.data().require_component_metadata()?.metadata.clone();
    let method_key = InvocationId(Uuid::new_v4());
    store
        .data_mut()
        .set_current_idempotency_key(method_key)
        .await;
    let method = AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: method_key,
        method_name: method_name.to_string(),
        allow_streams: false,
        input: input.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller,
        parent_invocation: None,
        scope_card: None,
        authority: None,
    };
    let lowered = lower_invocation(
        method.clone(),
        &metadata,
        &ResolvedOwnerContext::Agent(Box::new(parsed_agent_id.clone())),
        None,
    )?;
    match invoke_observed_and_traced(lowered, store, instance, None, None).await? {
        InvokeResult::Succeeded { result, .. } => Ok(*result),
        result => Err(WorkerExecutorError::runtime(format!(
            "entity method did not succeed: {result:?}"
        ))),
    }
}

async fn initialize_scoped_entity(
    instance: &Instance,
    store: &mut Store<TestWorkerCtx>,
) -> Result<(), WorkerExecutorError> {
    let agent = store.data().parsed_agent_id().unwrap();
    let caller = Caller::entry(
        store
            .data()
            .durable_ctx()
            .entity_invocation_scope()
            .unwrap()
            .calling_principal()
            .clone(),
    );
    initialize_entity(instance, store, &agent, caller).await
}

async fn reveal_entity_secret(
    instance: &Instance,
    store: &mut Store<TestWorkerCtx>,
    snapshot: SecretValuePayload,
) -> Result<Result<(), String>, WorkerExecutorError> {
    let agent = store.data().parsed_agent_id().unwrap();
    let caller = Caller::entry(
        store
            .data()
            .durable_ctx()
            .entity_invocation_scope()
            .unwrap()
            .calling_principal()
            .clone(),
    );
    let result = invoke_entity_method(
        instance,
        store,
        &agent,
        caller,
        "probe_secret_reveal",
        SchemaValue::Record {
            fields: vec![SchemaValue::Secret(snapshot)],
        },
    )
    .await?;
    let AgentInvocationResult::AgentMethod { output } = result else {
        return Err(WorkerExecutorError::runtime(
            "reveal probe did not return a method result",
        ));
    };
    Result::<(), String>::from_value(&output)
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
}

/// Builds the activation of a tool bound to an agent type at deployment revision 1. Unless set,
/// the tool is filesystem-incapable, has the default provision config, and may read every config
/// key and read and reveal every secret key.
pub(crate) struct ToolActivation {
    executable: ExecutableTarget,
    component_name: String,
    agent_type_name: AgentTypeName,
    tool_name: ToolName,
    account_id: AccountId,
    filesystem: FilesystemCapability,
    provision: ToolProvisionConfig,
    config_keys_readable: ConfigKeyScope,
    secret_keys_readable: SecretKeyScope,
    secret_keys_revealable: SecretKeyScope,
}

impl ToolActivation {
    pub(crate) fn new(
        executable: ExecutableTarget,
        component_name: &str,
        agent_type_name: AgentTypeName,
        tool_name: ToolName,
        account_id: AccountId,
    ) -> Self {
        Self {
            executable,
            component_name: component_name.to_string(),
            agent_type_name,
            tool_name,
            account_id,
            filesystem: FilesystemCapability::Incapable,
            provision: ToolProvisionConfig::default(),
            config_keys_readable: ConfigKeyScope::All,
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::All,
        }
    }

    pub(crate) fn filesystem(self, filesystem: FilesystemCapability) -> Self {
        Self { filesystem, ..self }
    }

    pub(crate) fn provision(self, provision: ToolProvisionConfig) -> Self {
        Self { provision, ..self }
    }

    pub(crate) fn config_keys(self, readable: ConfigKeyScope) -> Self {
        Self {
            config_keys_readable: readable,
            ..self
        }
    }

    pub(crate) fn secret_keys(self, readable: SecretKeyScope, revealable: SecretKeyScope) -> Self {
        Self {
            secret_keys_readable: readable,
            secret_keys_revealable: revealable,
            ..self
        }
    }

    pub(crate) fn build(self) -> EntityActivation {
        let Self {
            executable,
            component_name,
            agent_type_name,
            tool_name,
            account_id,
            filesystem,
            provision,
            config_keys_readable,
            secret_keys_readable,
            secret_keys_revealable,
        } = self;
        let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
        let source = ToolSource::Component {
            component_id: executable.component_id,
            component_revision: executable.component_revision,
            component_name: ComponentName(component_name),
        };
        let binding = CompiledToolBinding {
            deployment_revision,
            release_id: None,
            owner: ToolBindingOwner::AgentType { agent_type_name },
            tool_name,
            version: "1.0.0".to_string(),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
            account_id,
            account_email: AccountEmail::new("test@golem"),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            config_keys_readable,
            secret_keys_readable,
            secret_keys_revealable,
            filesystem_access: match filesystem {
                FilesystemCapability::Capable => ToolFilesystemAccess::Allowed,
                FilesystemCapability::Incapable => ToolFilesystemAccess::Denied,
            },
            source,
            shell: false,
        };

        EntityActivation::new(
            executable,
            deployment_revision,
            EntityActivationPolicy::Tool {
                implementation_name: binding.tool_name.clone(),
                provision,
                binding: Box::new(binding),
                mcp_import: None,
            },
            filesystem,
        )
        .unwrap()
    }
}

/// Runs one synthetic synchronous entity call beneath the public tool-routing layer.
///
/// The helper models an already-admitted primary invocation dispatching an entity: it establishes
/// the parent lane position, installs a live entity scope, starts a fresh entity Store, and waits
/// for its result. Tests retain the invocation closure so assertions about Store-local host state
/// remain visible at the call site.
pub(crate) async fn run_synchronous_entity_invocation<R, F>(
    active_agent: &ActiveAgent<TestWorkerCtx>,
    owner_metadata: Arc<Component>,
    owner_id: &OwnedAgentId,
    entity: &AgentEntity,
    activation: Arc<EntityActivation>,
    invoke: F,
) -> Result<R, WorkerExecutorError>
where
    R: Send + 'static,
    F: Send + 'static,
    F: for<'a> FnOnce(
        &'a Instance,
        &'a mut Store<TestWorkerCtx>,
        Caller,
    )
        -> Pin<Box<dyn Future<Output = Result<R, WorkerExecutorError>> + Send + 'a>>,
{
    let lane = active_agent.execution().lane();
    let parent_start = stage_invocation_started(active_agent).await?;
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let parent = lane
        .enter_primary(parent_start)
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    let caller = callers::agent(
        owner_id.agent_id,
        active_agent
            .primary()
            .get_initial_worker_metadata()
            .agent_type_name
            .unwrap(),
    );
    let scope = EntityInvocationScope::new(
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner_id.clone(),
                entity: entity.clone(),
            },
            parent_start.next(),
        )
        .unwrap(),
        parent_start,
        activation,
        caller.immediate.clone(),
        InvocationExecutionMode::Live,
        InvocationId(Uuid::from_u128(LIVE_IDS.0)),
        false,
        InvocationId(Uuid::from_u128(LIVE_IDS.1)),
    )
    .unwrap()
    .with_authority_wallet(active_agent.primary().get_wallet_cards().await?);
    stage_entity_boundary(active_agent, &scope).await?;
    let body = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        scope,
        Some(owner_metadata),
        EntityCallMode::Synchronous,
        move |instance, store| invoke(instance, store, caller),
        std::future::ready,
    )?;

    let result = body.await_result(&parent_id).await;
    drop(parent);
    if result.is_ok() {
        finish_entity_boundary(active_agent, parent_start.next()).await?;
        settle_staged_invocation(active_agent, parent_start).await?;
    }
    result
}

/// The last entry of the owner's oplog that `matches`.
async fn last_recorded(
    active: &ActiveAgent<TestWorkerCtx>,
    matches: impl Fn(&OplogEntry) -> bool,
) -> Option<OplogEntry> {
    let oplog = active.execution().oplog();
    let tip = oplog.current_oplog_index().await;
    oplog
        .read_exact(TEST_READ, OplogIndex::INITIAL, u64::from(tip))
        .await
        .unwrap()
        .into_values()
        .rev()
        .find(|entry| matches(entry))
}

/// Appends the `AgentInvocationStarted` of a new invocation that repeats the payload of the last
/// recorded invocation, pinned to the current wallet as an admitted invocation is, and returns
/// its index. Tests stage an entity boundary under it as the entity call of that invocation, and
/// end it with [`settle_staged_invocation`].
async fn stage_invocation_started(
    active: &ActiveAgent<TestWorkerCtx>,
) -> Result<OplogIndex, WorkerExecutorError> {
    let Some(OplogEntry::AgentInvocationStarted {
        operation,
        payload,
        trace_id,
        trace_states,
        invocation_context,
        ..
    }) = last_recorded(active, |entry| {
        matches!(entry, OplogEntry::AgentInvocationStarted { .. })
    })
    .await
    else {
        panic!("staging an invocation needs a recorded invocation to repeat");
    };
    let wallet_pin = active.execution().test_current_wallet_pin().await?;
    Ok(active
        .execution()
        .oplog()
        .add(OplogEntry::AgentInvocationStarted {
            ancestors: Default::default(),
            timestamp: Timestamp::now_utc(),
            invocation_id: InvocationId(Uuid::new_v4()),
            operation,
            payload,
            trace_id,
            trace_states,
            invocation_context,
            wallet_pin: Box::new(wallet_pin),
        })
        .await?)
}

/// Records the result and the settlement of the invocation that [`stage_invocation_started`]
/// staged at `anchor`, repeating the result of the last recorded invocation.
async fn settle_staged_invocation(
    active: &ActiveAgent<TestWorkerCtx>,
    anchor: OplogIndex,
) -> Result<(), WorkerExecutorError> {
    let oplog = active.execution().oplog();
    let OplogEntry::AgentInvocationStarted { invocation_id, .. } =
        oplog.read(TEST_READ, anchor).await.unwrap()
    else {
        panic!("expected a staged AgentInvocationStarted at {anchor}");
    };
    let Some(OplogEntry::AgentInvocationFinished {
        result,
        method_name,
        component_revision,
        ..
    }) = last_recorded(active, |entry| {
        matches!(entry, OplogEntry::AgentInvocationFinished { .. })
    })
    .await
    else {
        panic!("settling a staged invocation needs a recorded result to repeat");
    };
    oplog
        .add(OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::now_utc(),
            invocation_id,
            result,
            method_name,
            consumed_fuel: 0,
            component_revision,
            awaits_settlement: true,
            tool_contract: None,
        })
        .await?;
    oplog
        .add(OplogEntry::AgentInvocationSettled {
            timestamp: Timestamp::now_utc(),
            invocation_id,
            consumed_fuel: 0,
        })
        .await?;
    Ok(())
}

/// Records a boundary for a staged body, not an executor recovery or tool dispatch. The scope's
/// parent is the `AgentInvocationStarted` that [`stage_invocation_started`] staged, or the
/// `Start` of an enclosing entity body, as a production entity call records it.
async fn stage_entity_boundary(
    active: &ActiveAgent<TestWorkerCtx>,
    scope: &EntityInvocationScope,
) -> Result<(), WorkerExecutorError> {
    let empty = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::tuple(vec![])),
        SchemaValue::Tuple { elements: vec![] },
    );
    let activation = scope.activation();
    let mut layers = Vec::new();
    let leaf = if matches!(
        activation.policy(),
        EntityActivationPolicy::ToolMiddleware { .. }
    ) {
        let leaf = ToolActivation::new(
            activation.executable_opt().unwrap().clone(),
            "test:staged-leaf",
            AgentTypeName("StagedOwner".to_string()),
            ToolName::try_from("staged-leaf").unwrap(),
            AccountId::new(),
        )
        .filesystem(activation.filesystem())
        .build();
        layers.push(EntityInvocationPlanLayer::Middleware {
            activation: activation.as_ref().clone(),
            parameters: empty.clone(),
            skip_on_cache_hit: false,
            expected_definition: None,
            presented_definition: None,
            next_effective_definition: Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree { nodes: vec![] },
                schema: SchemaGraph::empty(),
            },
            compatibility: None,
        });
        leaf
    } else {
        activation.as_ref().clone()
    };
    layers.push(EntityInvocationPlanLayer::Tool { activation: leaf });
    let metadata = EntityInvocationRequest {
        entity: scope.invocation_id().entity_id().entity.clone(),
        call_mode: EntityCallMode::Synchronous,
        operation: EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
            attempt_ordinal: 0,
            command_path: vec!["staged".to_string()],
            args: vec![],
            has_stdin: false,
            has_stdout: false,
            declares_stdout: false,
            has_stderr: false,
            declares_stderr: false,
            output_contract: ToolOutputContract {
                result: None,
                errors: vec![],
            },
        }),
        caller: Caller::entry(scope.calling_principal().clone()),
        plan: EntityInvocationPlanReference::Root {
            plan: EntityInvocationPlan::new(layers).unwrap(),
        },
        authority_wallet: active.primary().get_wallet_cards().await?,
        env_overlay: Default::default(),
    };
    let index = active
        .execution()
        .oplog()
        .add(OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(scope.parent_start_index()),
            function_name: HostFunctionName::GolemEntityInvoke,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(
                HostRequest::EntityInvocation(HostRequestEntityInvocation {
                    metadata: desert_rust::serialize_to_byte_vec(&metadata).unwrap(),
                    input: empty,
                    stream_session_idempotency_key: *scope.stream_session_idempotency_key(),
                }),
            ))),
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        })
        .await?;
    assert_eq!(index, scope.invocation_id().start_index());
    Ok(())
}

async fn record_entity_self_wallet(
    active: &ActiveAgent<TestWorkerCtx>,
    entity_start_index: OplogIndex,
    cards: &[StoredCard],
) -> Result<(), WorkerExecutorError> {
    let call = (
        HostFunctionName::GolemPermissionsSelfWallet,
        DurableFunctionType::ReadLocal,
        Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        Some(OplogPayload::Inline(Box::new(
            HostResponse::PermissionWallet(HostResponsePermissionWallet {
                cards: cards.iter().map(|card| serialize(card).unwrap()).collect(),
                scope_card: None,
            }),
        ))),
        None,
    );
    record_entity_call(active, entity_start_index, None, &call).await
}

async fn record_live_card_liveness(
    active: &ActiveAgent<TestWorkerCtx>,
    entity_start: OplogIndex,
    ordinal: Option<u64>,
    card: &StoredCard,
) -> Result<(), WorkerExecutorError> {
    let call = (
        HostFunctionName::GolemPermissionsCardLiveness,
        DurableFunctionType::ReadRemote,
        Some(OplogPayload::Inline(Box::new(
            HostRequest::PermissionCardLiveness(HostRequestPermissionCardLiveness {
                card_id: card.card_id().0,
            }),
        ))),
        Some(OplogPayload::Inline(Box::new(
            HostResponse::PermissionCardLiveness(HostResponsePermissionCardLiveness {
                liveness: SerializablePermissionCardLiveness::Live(serialize(card).unwrap()),
            }),
        ))),
        None,
    );
    record_entity_call(active, entity_start, ordinal, &call).await
}

async fn finish_entity_boundary(
    active: &ActiveAgent<TestWorkerCtx>,
    start_index: OplogIndex,
) -> Result<(), WorkerExecutorError> {
    let terminal = SerializableToolOperationTerminal {
        body_execution: SerializableEntityBodyExecution::Executed,
        result: RecordedToolResult::Success(None),
        admission_refusal: None,
    };
    active
        .execution()
        .oplog()
        .add(OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index,
            response: Some(OplogPayload::Inline(Box::new(
                HostResponse::EntityInvocation(HostResponseEntityInvocation { terminal }),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        })
        .await?;
    Ok(())
}

pub(crate) fn middleware_activation(
    executable: ExecutableTarget,
    middleware_name: ToolMiddlewareName,
) -> EntityActivation {
    EntityActivation::new(
        executable,
        DeploymentRevision::try_from(1_u64).unwrap(),
        EntityActivationPolicy::ToolMiddleware {
            middleware_name,
            provision: ToolProvisionConfig::default(),
            config_keys_readable: Default::default(),
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::All,
            filesystem_access: ToolFilesystemAccess::Denied,
        },
        FilesystemCapability::Incapable,
    )
    .unwrap()
}

async fn completed_entity_replay_rejects_positional_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    record_policy_removal: bool,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("RpcCounter", "completed-positional-tail"),
        "get_value",
    )
    .await?;
    let active = &owner.active;
    let entity = AgentEntity::ToolMiddleware(
        ToolMiddlewareName::try_from("completed-positional-tail").unwrap(),
    );
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        ToolMiddlewareName::try_from("completed-positional-tail").unwrap(),
    ));
    let parent_start = stage_invocation_started(active).await?;
    let entity_start = parent_start.next();
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let lane = active.execution().lane();
    let primary = lane.enter_primary(parent_start)?;
    let live_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    stage_entity_boundary(active, &live_scope).await?;
    active
        .start_entity_invocation(
            parent_id.clone(),
            callers::anonymous(),
            live_scope,
            Some(owner.metadata.clone()),
            EntityCallMode::Synchronous,
            move |_instance, store| {
                Box::pin(async move {
                    if record_policy_removal {
                        RetryHost::remove_retry_policy(
                            store.data_mut().durable_ctx_mut(),
                            "completed-positional-tail".to_string(),
                        )
                        .await?;
                    }
                    Ok(())
                })
            },
            std::future::ready,
        )?
        .await_result(&parent_id)
        .await?;
    finish_entity_boundary(active, entity_start).await?;
    drop(primary);
    active
        .execution()
        .commit(CommitLevel::Always)
        .await
        .unwrap();

    install_replay(&owner, parent_start, None).await?;
    let replay_claim = claim_replay(&owner, parent_start, entity_start).await?;
    let before = active.execution().oplog().current_oplog_index().await;
    let replay = active.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        owner.scope(
            &entity,
            entity_start,
            parent_start,
            activation,
            InvocationExecutionMode::ReplayingCompleted,
            REPLAY_IDS,
        ),
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                let policy = NamedRetryPolicy::default_from_config(&Default::default());
                let (first, second) = if record_policy_removal {
                    (
                        RetryHost::set_retry_policy(ctx, policy.into())
                            .await
                            .expect_err("a mismatched positional call must fail"),
                        RetryHost::remove_retry_policy(
                            ctx,
                            "completed-positional-tail".to_string(),
                        )
                        .await
                        .expect_err("a failed mismatch must not make the entity live"),
                    )
                } else {
                    (
                        RetryHost::remove_retry_policy(
                            ctx,
                            "completed-positional-tail".to_string(),
                        )
                        .await
                        .expect_err("a completed entity must reject a new positional call"),
                        RetryHost::set_retry_policy(ctx, policy.into())
                            .await
                            .expect_err("a rejected positional call must not make the entity live"),
                    )
                };
                let first = first.to_string();
                let second = second.to_string();
                if record_policy_removal {
                    assert!(first.contains("SetRetryPolicy"), "{first}");
                    assert!(first.contains("RemoveRetryPolicy"), "{first}");
                    assert!(second.contains("RemoveRetryPolicy"), "{second}");
                } else {
                    assert!(first.contains("RemoveRetryPolicy"), "{first}");
                    assert!(second.contains("SetRetryPolicy"), "{second}");
                }
                Ok(())
            })
        },
        std::future::ready,
    )?;
    replay.await_result(&parent_id).await?;
    assert_eq!(
        before,
        active.execution().oplog().current_oplog_index().await
    );
    replay_claim.settle().await?;
    settle_staged_invocation(active, parent_start).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn retry_decisions_replay_jitter_and_typed_errors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("RpcCounter", "retry-decisions"),
        "get_value",
    )
    .await?;
    let active = &owner.active;
    let name = ToolMiddlewareName::try_from("retry-decisions").unwrap();
    let entity = AgentEntity::ToolMiddleware(name.clone());
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        name,
    ));
    let parent_start = stage_invocation_started(active).await?;
    let entity_start = parent_start.next();
    let lane = active.execution().lane();
    let live_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    let selector_fallback = RetryPolicy::CountBox {
        max_retries: 3,
        inner: Box::new(RetryPolicy::Periodic(Duration::from_secs(2))),
    };

    // Live pass: the body records its retry decisions and typed errors.
    let primary = lane.enter_primary(parent_start)?;
    stage_entity_boundary(active, &live_scope).await?;
    let live =
        run_retry_decisions(&owner, live_scope, parent_start, selector_fallback.clone()).await?;
    assert!(live.delay.is_some());
    assert!(live.unbounded_error.contains("finite"));
    assert!(live.selector_error.contains("selector-attempt"));
    assert_eq!(live.missing_selector.as_ref(), Some(&selector_fallback));
    finish_entity_boundary(active, entity_start).await?;
    drop(primary);
    active
        .execution()
        .commit(CommitLevel::Always)
        .await
        .map_err(|fence| anyhow::anyhow!("retry test commit fenced: {fence:?}"))?;
    install_replay(&owner, parent_start, None).await?;

    // Replay pass: the completed body returns the live decisions without appending to the oplog.
    let replay_claim = claim_replay(&owner, parent_start, entity_start).await?;
    let before = active.execution().oplog().current_oplog_index().await;
    let replay_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation,
        InvocationExecutionMode::ReplayingCompleted,
        REPLAY_IDS,
    );
    let replayed =
        run_retry_decisions(&owner, replay_scope, parent_start, selector_fallback).await?;
    assert_eq!(replayed, live);
    assert_eq!(
        before,
        active.execution().oplog().current_oplog_index().await
    );
    replay_claim.settle().await?;
    settle_staged_invocation(active, parent_start).await?;
    Ok(())
}

/// What one run of the retry-decision entity body returned.
#[derive(Debug, PartialEq)]
struct RetryDecisions {
    state: Vec<u8>,
    delay: Option<u64>,
    unbounded_error: String,
    selector_error: String,
    missing_selector: Option<RetryPolicy>,
}

/// Runs the retry-decision entity body in `scope` beneath the invocation at `parent_start`.
/// The body sets a selector fallback and a strict selector policy, resolves a policy without and
/// with a mistyped selector property, and asks for the next delay of a jittered and of an
/// unbounded saga policy.
async fn run_retry_decisions(
    owner: &EntityOwner,
    scope: EntityInvocationScope,
    parent_start: OplogIndex,
    selector_fallback_policy: RetryPolicy,
) -> anyhow::Result<RetryDecisions> {
    let parent_id = OwnerInvocationId::Agent(parent_start);
    let result = owner
        .active
        .start_entity_invocation(
            parent_id.clone(),
            callers::anonymous(),
            scope,
            Some(owner.metadata.clone()),
            EntityCallMode::Synchronous,
            move |_instance, store| {
                Box::pin(async move {
                    let ctx = store.data_mut().durable_ctx_mut();
                    RetryHost::set_retry_policy(
                        ctx,
                        NamedRetryPolicy {
                            name: "selector-fallback".into(),
                            priority: 1,
                            predicate: Predicate::True,
                            policy: selector_fallback_policy,
                        }
                        .into(),
                    )
                    .await?;
                    RetryHost::set_retry_policy(
                        ctx,
                        NamedRetryPolicy {
                            name: "strict-selector".into(),
                            priority: u32::MAX,
                            predicate: Predicate::PropGt {
                                property: "selector-attempt".into(),
                                value: PredicateValue::Integer(0),
                            },
                            policy: RetryPolicy::Never,
                        }
                        .into(),
                    )
                    .await?;
                    let missing_selector = RetryHost::resolve_retry_policy(
                        ctx,
                        "saga".into(),
                        "test:retry".into(),
                        vec![],
                    )
                    .await?
                    .map_err(anyhow::Error::msg)?
                    .map(RetryPolicy::try_from)
                    .transpose()
                    .map_err(anyhow::Error::msg)?;
                    let selector_error = RetryHost::resolve_retry_policy(
                        ctx,
                        "saga".into(),
                        "test:retry".into(),
                        vec![(
                            "selector-attempt".into(),
                            PredicateValue::Text("invalid".into()).into(),
                        )],
                    )
                    .await?
                    .expect_err("a mistyped selector property must be a typed error");
                    let policy = RetryPolicy::CountBox {
                        max_retries: 1,
                        inner: Box::new(RetryPolicy::Jitter {
                            factor: 0.5,
                            inner: Box::new(RetryPolicy::Periodic(Duration::from_secs(1))),
                        }),
                    };
                    let decision = RetryHost::next_retry_delay(
                        ctx,
                        Some(policy.into()),
                        vec![],
                        0,
                        "saga".into(),
                        "test:retry".into(),
                        vec![],
                    )
                    .await?
                    .map_err(anyhow::Error::msg)?;
                    let unbounded_error = RetryHost::next_retry_delay(
                        ctx,
                        Some(RetryPolicy::Immediate.into()),
                        vec![],
                        0,
                        "saga".into(),
                        "test:retry".into(),
                        vec![],
                    )
                    .await?
                    .expect_err("unbounded saga must return a typed error");
                    Ok(RetryDecisions {
                        state: decision.state,
                        delay: decision.delay,
                        unbounded_error,
                        selector_error,
                        missing_selector,
                    })
                })
            },
            std::future::ready,
        )?
        .await_result(&parent_id)
        .await?;
    Ok(result)
}

#[test]
#[timeout("120s")]
async fn completed_entity_replay_rejects_positional_calls_at_its_terminal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    completed_entity_replay_rejects_positional_calls(last_unique_id, deps, agent_rpc_rust, false)
        .await
}

#[test]
#[timeout("120s")]
async fn completed_entity_replay_rejects_a_wrong_positional_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    completed_entity_replay_rejects_positional_calls(last_unique_id, deps, agent_rpc_rust, true)
        .await
}

#[test]
#[timeout("120s")]
async fn incomplete_tool_config_tail_reauthorizes_without_rejecting_recorded_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let secret_id = AgentSecretId::new();
    let secret_path = CanonicalAgentSecretPath(vec!["walletSecret".to_string()]);
    let secret = owner_secret(
        context.default_environment_id,
        secret_id,
        secret_path.clone(),
        "not-observed".to_string(),
    )?;
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    environment_state.set_agent_secret(secret);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .update_agent_provision_config("RpcCounter", |config| {
            config.initial_permissions.lower_bound.negative.extend([
                parse_polymorphic_permission("config(?agent) @ * : read : foo").unwrap(),
                parse_polymorphic_permission("secret(?env) @ * : reveal : walletSecret").unwrap(),
            ]);
        })
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("RpcCounter", "config-tail-authorization"),
        "get_value",
    )
    .await?;
    let active_agent = &owner.active;
    let middleware_name = ToolMiddlewareName::try_from("config-tail-authorization").unwrap();
    let entity = AgentEntity::ToolMiddleware(middleware_name.clone());
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        middleware_name,
    ));
    let expected_graph = try_into_schema_graph::<Option<i32>>()?;
    let expected = encode_graph(&expected_graph)?;
    let secret_snapshot = SecretValuePayload {
        secret_id: secret_id.0,
        environment_id: context.default_environment_id.0.into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: Some(vec!["walletSecret".to_string()]),
        resolved_at: jiff::Timestamp::now(),
        category: None,
    };
    let lane = active_agent.execution().lane();
    let parent_start = stage_invocation_started(active_agent).await?;
    let entity_start = parent_start.next();
    let parent_id = OwnerInvocationId::Agent(parent_start);

    let primary = lane.enter_primary(parent_start)?;
    let live_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    stage_entity_boundary(active_agent, &live_scope).await?;
    let live = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        live_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        {
            let expected = expected.clone();
            let secret_snapshot = secret_snapshot.clone();
            move |instance, store| {
                Box::pin(async move {
                    let ctx = store.data_mut().durable_ctx_mut();
                    let result =
                        AgentHost::get_config_value(ctx, vec!["foo".to_string()], expected).await?;
                    assert!(
                        matches!(result, Err(ConfigValueError::PermissionDenied)),
                        "the wallet-negative config read must be durably denied"
                    );
                    initialize_scoped_entity(instance, store).await?;
                    let reveal = reveal_entity_secret(instance, store, secret_snapshot).await?;
                    assert_eq!(
                        reveal,
                        Err("SecretError::Unavailable(\"secret permission denied\")".to_string()),
                        "the wallet-negative secret reveal must be durably denied"
                    );
                    GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut())
                        .await?;
                    Ok(())
                })
            }
        },
        std::future::ready,
    )?;
    live.await_result(&parent_id).await?;
    finish_entity_boundary(active_agent, entity_start).await?;
    drop(primary);
    active_agent
        .execution()
        .commit(CommitLevel::Always)
        .await
        .unwrap();

    let (live_tip, live_entries) = owner_entries(&owner, parent_start).await;
    let config_start = start_of(&live_entries, HostFunctionName::GolemAgentGetConfigValue)
        .expect("live config denial must have a Start");
    let config_end =
        end_of(&live_entries, config_start).expect("live config denial must have an End");
    let config_repair_expected = expected.clone();

    install_replay(&owner, parent_start, Some(config_end..=live_tip)).await?;

    let replay_claim = claim_replay(&owner, parent_start, entity_start).await?;
    let replay_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation.clone(),
        InvocationExecutionMode::ReplayingIncomplete,
        (5, 6),
    );
    let replay_parent_id = parent_id.clone();
    let replay = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        replay_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                ctx.test_install_entity_tool_operation(
                    replay_parent_id,
                    EntityCallMode::Synchronous,
                )?;
                let recorded = AgentHost::get_config_value(
                    ctx,
                    vec!["foo".to_string()],
                    config_repair_expected,
                )
                .await?;
                GolemApiHost::generate_idempotency_key(ctx).await?;
                Ok(recorded)
            })
        },
        std::future::ready,
    )?;
    let recorded = replay.await_result(&parent_id).await?;
    replay_claim.settle().await?;
    settle_staged_invocation(active_agent, parent_start).await?;
    assert!(
        matches!(recorded, Err(ConfigValueError::PermissionDenied)),
        "a Start-only repair must rerun authorization instead of defaulting to allowed: {recorded:?}"
    );

    Ok(())
}

#[test]
#[timeout("120s")]
async fn incomplete_tool_reveal_tail_reauthorizes_wallet(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    run_incomplete_tool_reveal_tail_reauthorization(last_unique_id, deps, agent_rpc_rust, false)
        .await
}

#[test]
#[timeout("120s")]
async fn incomplete_tool_reveal_authority_error_preserves_durable_call_trap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    run_incomplete_tool_reveal_tail_reauthorization(last_unique_id, deps, agent_rpc_rust, true)
        .await
}

async fn run_incomplete_tool_reveal_tail_reauthorization(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    fail_authority_check: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let secret_id = AgentSecretId::new();
    let secret_path = CanonicalAgentSecretPath(vec!["walletSecret".to_string()]);
    let fail_checks = Arc::new(AtomicBool::new(false));
    let secret = owner_secret(
        context.default_environment_id,
        secret_id,
        secret_path,
        "not-observed".to_string(),
    )?;
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    environment_state.set_agent_secret(secret);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let fail_checks = fail_checks.clone();
                move || {
                    Arc::new(FailingCheckCardService {
                        fail_checks: fail_checks.clone(),
                    })
                }
            })),
            ..Default::default()
        }
        .with_environment_state(&environment_state),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .update_agent_provision_config("RpcCounter", |config| {
            config.initial_permissions.lower_bound.negative.push(
                parse_polymorphic_permission("secret(?env) @ * : reveal : walletSecret").unwrap(),
            );
        })
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("RpcCounter", "reveal-tail-authorization"),
        "get_value",
    )
    .await?;
    let active_agent = &owner.active;
    let middleware_name = ToolMiddlewareName::try_from("reveal-tail-authorization").unwrap();
    let entity = AgentEntity::ToolMiddleware(middleware_name.clone());
    let activation = Arc::new(middleware_activation(
        ExecutableTarget::new(component.id, component.revision),
        middleware_name,
    ));
    let snapshot = SecretValuePayload {
        secret_id: secret_id.0,
        environment_id: context.default_environment_id.0.into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: Some(vec!["walletSecret".to_string()]),
        resolved_at: jiff::Timestamp::now(),
        category: None,
    };
    let lane = active_agent.execution().lane();
    let parent_start = stage_invocation_started(active_agent).await?;
    let entity_start = parent_start.next();
    let parent_id = OwnerInvocationId::Agent(parent_start);

    let primary = lane.enter_primary(parent_start)?;
    let live_scope = owner.scope(
        &entity,
        entity_start,
        parent_start,
        activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    stage_entity_boundary(active_agent, &live_scope).await?;
    let live = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        live_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        {
            let snapshot = snapshot.clone();
            move |instance, store| {
                Box::pin(async move {
                    initialize_scoped_entity(instance, store).await?;
                    let denied = reveal_entity_secret(instance, store, snapshot).await?;
                    assert_eq!(
                        denied,
                        Err("SecretError::Unavailable(\"secret permission denied\")".to_string()),
                        "wallet-negative reveal must be denied"
                    );
                    GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut())
                        .await?;
                    Ok(())
                })
            }
        },
        std::future::ready,
    )?;
    live.await_result(&parent_id).await?;
    finish_entity_boundary(active_agent, entity_start).await?;
    drop(primary);
    active_agent
        .execution()
        .commit(CommitLevel::Always)
        .await
        .unwrap();
    let (live_tip, entries) = owner_entries(&owner, parent_start).await;
    let reveal_start = start_of(&entries, HostFunctionName::GolemSecretsReveal)
        .expect("live reveal denial must have a Start");
    let reveal_end = end_of(&entries, reveal_start).expect("live reveal denial must have an End");

    install_replay(&owner, parent_start, Some(reveal_end..=live_tip)).await?;
    let replay_claim = claim_replay(&owner, parent_start, entity_start).await?;
    let replay_parent_id = parent_id.clone();
    let replay_executor = executor.clone();
    let replay_agent = owner.id.agent_id;
    let replay = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        owner.scope(
            &entity,
            entity_start,
            parent_start,
            activation,
            InvocationExecutionMode::ReplayingIncomplete,
            (7, 8),
        ),
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        {
            let fail_checks = fail_checks.clone();
            move |instance, store| {
                Box::pin(async move {
                    let ctx = store.data_mut().durable_ctx_mut();
                    ctx.test_install_entity_tool_operation(
                        replay_parent_id,
                        EntityCallMode::Synchronous,
                    )?;
                    initialize_scoped_entity(instance, store).await?;
                    if fail_authority_check {
                        replay_executor
                            .queue_card_install(&replay_agent, registry_test_card())
                            .await
                            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                    }
                    fail_checks.store(fail_authority_check, Ordering::SeqCst);
                    let repaired = reveal_entity_secret(instance, store, snapshot).await?;
                    GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut())
                        .await?;
                    Ok(repaired)
                })
            }
        },
        std::future::ready,
    )?;
    let replay_result = replay.await_result(&parent_id).await;
    replay_claim.settle().await?;
    settle_staged_invocation(active_agent, parent_start).await?;
    if fail_authority_check {
        let error = replay_result.expect_err("authority synchronization failure must escape");
        let error = format!("{error:?}");
        assert!(
            error.contains("synthetic card authority failure"),
            "the authority failure must remain the recoverable error: {error}"
        );
        assert!(
            !error.contains("unfinished NotCancellable durable call"),
            "the live durable-call handle must be abandoned through its trap boundary: {error}"
        );
    } else {
        let repaired = replay_result?;
        assert_eq!(
            repaired,
            Err("SecretError::Unavailable(\"secret permission denied\")".to_string()),
            "a Start-only reveal repair must rerun current wallet authorization"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn gol838_retained_entity_roots_survive_body_cleanup_and_detached_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "retained-scope-interest"),
        "healthcheck",
    )
    .await?;
    let active = &owner.active;
    let tool = ToolName::try_from("retained-interest").unwrap();
    let entity = AgentEntity::Tool(tool.clone());
    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:retained-interest",
            owner.agent.agent_type.clone(),
            tool,
            context.account_id,
        )
        .build(),
    );
    let start = active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let parent_id = OwnerInvocationId::Agent(start);
    let parent = active.execution().lane().enter_primary(start)?;
    let shared = CardId::new();
    let first_root = CardId::new();
    let second_root = CardId::new();
    let mut bodies = Vec::new();
    for (offset, root) in [first_root, second_root].into_iter().enumerate() {
        let scope = owner
            .scope(
                &entity,
                OplogIndex::from_u64(u64::from(start) + offset as u64 + 1),
                start,
                activation.clone(),
                InvocationExecutionMode::Live,
                LIVE_IDS,
            )
            .with_invocation_scope_card(Some(ScopeCard {
                scope_card_id: CardId::new(),
                root_card_ids: vec![shared, root],
                lower_positive: Vec::new(),
                lower_negative: Vec::new(),
                upper_positive: Vec::new(),
                upper_negative: Vec::new(),
                expires_at: None,
            }));
        let (cleaned, cleanup) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let handle = active.start_entity_invocation(
            parent_id.clone(),
            callers::anonymous(),
            scope,
            Some(owner.metadata.clone()),
            EntityCallMode::Synchronous,
            move |_, store| {
                Box::pin(async move {
                    assert!(store.data().entity_invocation_scope().is_some());
                    Ok(())
                })
            },
            move |result| async move {
                // The runner has cleared execution scope before it invokes this finalizer,
                // but still owns the same retained Store.
                cleaned.send(()).unwrap();
                released.await.unwrap();
                result
            },
        )?;
        cleanup.await?;
        bodies.push((handle, release));
    }
    let tracked = executor.active_agents().tracked_card_ids().await;
    for root in [shared, first_root, second_root] {
        assert!(tracked.contains(&root));
    }
    let (second, release_second) = bodies.pop().unwrap();
    let (first, release_first) = bodies.pop().unwrap();
    drop(first); // Detach the caller; the retained Store must still keep its roots.
    assert!(
        executor
            .active_agents()
            .tracked_card_ids()
            .await
            .contains(&first_root)
    );
    release_first.send(()).unwrap();
    within(
        GATE_TIMEOUT,
        "the first settlement to drop its root",
        async {
            while executor
                .active_agents()
                .tracked_card_ids()
                .await
                .contains(&first_root)
            {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    let tracked = executor.active_agents().tracked_card_ids().await;
    assert!(
        tracked.contains(&shared),
        "first settlement must not erase the sibling's shared root"
    );
    assert!(tracked.contains(&second_root));
    release_second.send(()).unwrap();
    second.await_result(&parent_id).await?;
    drop(parent);
    let tracked = executor.active_agents().tracked_card_ids().await;
    for root in [shared, first_root, second_root] {
        assert!(!tracked.contains(&root));
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn executor_shutdown_refuses_eviction_while_admitted_stop_is_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.agent_status_flush.enabled = false;
            })),
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "shutdown-memory-eviction"),
        "healthcheck",
    )
    .await?;
    let worker = owner.active.primary();
    within(GATE_TIMEOUT, "the primary invocation to settle", async {
        while worker.eviction_class().await != Some(EvictionClass::LoadedIdle) {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let metrics = golem_worker_executor::metrics::register_all();
    let eviction_count = || -> f64 {
        metrics
            .gather()
            .iter()
            .filter(|family| family.name() == "golem_worker_eviction_total")
            .flat_map(|family| family.get_metric())
            .filter(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == "class" && label.value() == "LoadedIdle")
            })
            .map(|metric| metric.get_counter().value())
            .sum()
    };
    let evictions_before = eviction_count();
    let status_write = faults.pause_next("update_status");
    let mut eviction = Box::pin(worker.stop_if_evictable(EvictionClass::LoadedIdle));
    assert!(futures::poll!(eviction.as_mut()).is_pending());
    within(
        GATE_TIMEOUT,
        "the eviction's forced status write",
        status_write.entered(),
    )
    .await?;
    assert!(!owner.active.entity_metadata().accepting_entities);
    drop(eviction);

    let mut shutdown = Box::pin(executor.shutdown_and_wait_for_invocation_loops());
    assert!(futures::poll!(shutdown.as_mut()).is_pending());
    // The first eviction still holds the lifecycle lock. A stopped executor must refuse
    // another eviction instead of spawning a transaction that waits for that lock.
    let late_eviction = within(
        GATE_TIMEOUT,
        "refusal of eviction after shutdown closes admission",
        worker.stop_if_evictable(EvictionClass::LoadedIdle),
    )
    .await;
    status_write.release();
    assert!(
        matches!(late_eviction, Ok(false)),
        "shutdown must reject eviction without waiting for the lifecycle lock: {late_eviction:?}"
    );
    within(GATE_TIMEOUT, "shutdown after the eviction write", shutdown).await??;
    assert!(
        eviction_count() >= evictions_before + 1.0,
        "the detached stop must count the eviction after its caller is cancelled"
    );
    assert!(
        !worker.stop_if_evictable(EvictionClass::LoadedIdle).await,
        "a stopped executor must reject new eviction transactions"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn cancelled_memory_eviction_reopens_entities_after_lock_contention(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "cancelled-memory-eviction"),
        "healthcheck",
    )
    .await?;
    let worker = owner.active.primary();
    let mut started = executor
        .gate_next_invocation_started_append(&owner.id.agent_id)
        .await;
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = owner.agent.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, "healthcheck", data_value!())
                .await
        })
    };
    within(
        GATE_TIMEOUT,
        "the Started append holding the lifecycle lock",
        started.entered(),
    )
    .await?;
    let mut finished = executor
        .gate_next_invocation_finished_append(&owner.id.agent_id)
        .await;
    let mut eviction = Box::pin(worker.stop_if_evictable(EvictionClass::LoadedIdle));
    assert!(futures::poll!(eviction.as_mut()).is_pending());
    within(
        GATE_TIMEOUT,
        "memory eviction to fence entity admission",
        async {
            while owner.active.entity_metadata().accepting_entities {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    // Started still holds the real lifecycle mutex. Cancelling this caller must leave an
    // independent owner for revalidation and for reopening this exact entity generation.
    drop(eviction);
    drop(started);
    within(
        GATE_TIMEOUT,
        "the invocation to reach its Finished append",
        finished.entered(),
    )
    .await?;
    within(
        GATE_TIMEOUT,
        "failed eviction revalidation to reopen entities",
        async {
            while !owner.active.entity_metadata().accepting_entities {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    assert!(worker.is_loaded().await);
    drop(finished);
    invocation.await??;
    within(GATE_TIMEOUT, "the primary invocation to settle", async {
        while worker.eviction_class().await != Some(EvictionClass::LoadedIdle) {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:cancelled-memory-eviction",
            owner.agent.agent_type.clone(),
            ToolName::try_from("eviction-probe").unwrap(),
            context.account_id,
        )
        .build(),
    );
    let root_start = owner
        .active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let root_id = OwnerInvocationId::Agent(root_start);
    let root = owner.active.execution().lane().enter_primary(root_start)?;
    let scope = owner.scope(
        &activation.entity(),
        root_start.next(),
        root_start,
        activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    let entity = owner.active.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        |_, _| Box::pin(async { Ok(()) }),
        std::future::ready,
    )?;
    entity.await_result(&root_id).await?;
    drop(root);
    executor
        .invoke_and_await_agent(&component, &owner.agent, "healthcheck", data_value!())
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn transient_entity_store_uses_owner_execution_and_scoped_cleanup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let owner_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let alternate_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let owner = EntityOwner::start(
        &executor,
        &owner_component,
        agent_key!("Clock", "entity-owner"),
        "healthcheck",
    )
    .await?;
    let active_agent = &owner.active;
    assert_eq!(active_agent.owner_id(), &owner.id);
    assert_eq!(active_agent.execution().owner_id(), &owner.id);
    assert!(Arc::ptr_eq(
        &active_agent.execution(),
        &active_agent.primary().owner_execution()
    ));
    assert!(Arc::ptr_eq(
        &active_agent.resources(),
        &active_agent.primary().owner_runtime_resources()
    ));

    let tool_name = ToolName::try_from("phase-two-test").unwrap();
    transient_alternate_executable_activates_its_own_component(
        &owner,
        &context,
        &owner_component,
        &alternate_component,
        &tool_name,
    )
    .await?;

    let owner_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(owner_component.id, owner_component.revision),
            "test:owner-entity",
            owner.agent.agent_type.clone(),
            tool_name.clone(),
            context.account_id,
        )
        .build(),
    );
    let entity = AgentEntity::Tool(tool_name);
    let ScopedInvocation {
        scope,
        outer_start,
        after,
    } = transient_scoped_invocation_appends_to_owner_oplog(&owner, owner_activation, entity)
        .await?;
    let second_start =
        transient_failing_export_returns_its_error(&owner, &scope, outer_start, after).await?;
    let cancellation_start =
        transient_caller_cancellation_does_not_cancel_execution(&owner, &scope, second_start)
            .await?;
    transient_body_panic_becomes_an_error(&owner, &scope, cancellation_start).await?;

    Ok(())
}

/// An entity host of another component resolves that component's metadata and instantiates
/// its Store.
async fn transient_alternate_executable_activates_its_own_component(
    owner: &EntityOwner,
    context: &TestContext,
    owner_component: &ComponentDto,
    alternate_component: &ComponentDto,
    tool_name: &ToolName,
) -> anyhow::Result<()> {
    let alternate_activation = ToolActivation::new(
        ExecutableTarget::new(alternate_component.id, alternate_component.revision),
        "test:alternate-entity",
        owner.agent.agent_type.clone(),
        tool_name.clone(),
        context.account_id,
    )
    .build();
    let alternate_host = owner
        .active
        .entity_instance_host(&alternate_activation, Some(owner.metadata.clone()))?;
    let (_, alternate_metadata) = alternate_host.activate().await?;
    assert_eq!(alternate_metadata.id, alternate_component.id);
    assert_ne!(alternate_metadata.id, owner_component.id);
    drop(alternate_host.instantiate_entity().await?);
    Ok(())
}

/// The first scoped invocation of the transient entity Store test: its scope, the index of its
/// entity call, and the owner oplog tip after it.
struct ScopedInvocation {
    scope: EntityInvocationScope,
    outer_start: OplogIndex,
    after: OplogIndex,
}

/// A scoped invocation runs an export with durable calls in a filesystem-incapable entity Store,
/// which appends to the owner oplog and grows its own memory without a `GrowMemory` entry.
async fn transient_scoped_invocation_appends_to_owner_oplog(
    owner: &EntityOwner,
    owner_activation: Arc<EntityActivation>,
    entity: AgentEntity,
) -> anyhow::Result<ScopedInvocation> {
    let active_agent = &owner.active;
    let host =
        active_agent.entity_instance_host(&owner_activation, Some(owner.metadata.clone()))?;
    let owner_oplog = active_agent.execution().oplog();
    let before = owner_oplog.current_oplog_index().await;
    let hosted = host.instantiate_entity().await?;
    let outer_start = before.next();
    let caller = owner.caller.clone();
    let scope = owner.scope(
        &entity,
        outer_start,
        before,
        owner_activation,
        InvocationExecutionMode::Live,
        (9, 10),
    );

    let invoked_scope = scope.clone();
    hosted
        .invoke_scoped(scope.clone(), caller.clone(), move |instance, store| {
            Box::pin(async move {
                assert_eq!(store.data().entity_invocation_scope(), Some(&invoked_scope));
                assert!(
                    PreopensHost::get_directories(store.data_mut().durable_ctx_mut())
                        .await
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                        .is_empty(),
                    "filesystem-incapable entity Stores must have no preopens"
                );
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(instance, store, &parsed_agent_id, caller.clone()).await?;
                let result = invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    caller,
                    "sleep_p3",
                    data_value!(0_u64).value().clone(),
                )
                .await?;
                assert!(matches!(result, AgentInvocationResult::AgentMethod { .. }));
                let initial_bytes = store.data().durable_ctx().total_linear_memory_size();
                let memory = store
                    .linear_memories()
                    .iter()
                    .find_map(|memory| match memory {
                        StoreMemory::Unshared(memory) => Some(*memory),
                        StoreMemory::Shared(_) => None,
                    })
                    .expect("test component must have unshared linear memory");
                for _ in 0..2 {
                    memory.grow_async(&mut *store, 1).await.map_err(|error| {
                        WorkerExecutorError::runtime(format!(
                            "failed to grow entity test memory: {error}"
                        ))
                    })?;
                }
                assert_eq!(
                    store.data().durable_ctx().total_linear_memory_size(),
                    initial_bytes + 2 * 65_536,
                    "post-instantiation entity growth must use the reconciled memory total"
                );
                Ok(())
            })
        })
        .await?;

    let (after, appended) = owner_entries(owner, before).await;
    assert!(after > before);
    assert!(
        appended
            .values()
            .any(|entry| matches!(entry, OplogEntry::Start { .. })),
        "the entity export's durable clock call must append to the owner oplog"
    );
    assert!(
        appended
            .values()
            .any(|entry| matches!(entry, OplogEntry::End { .. })),
        "the entity export's durable clock call must finish in the owner oplog"
    );
    assert!(
        appended
            .values()
            .all(|entry| !matches!(entry, OplogEntry::GrowMemory { .. })),
        "entity memory growth must not mutate the primary's durable startup-memory state"
    );
    Ok(ScopedInvocation {
        scope,
        outer_start,
        after,
    })
}

/// A failing export returns its own error from a second Store of the same activation. Returns
/// the index of its entity call.
async fn transient_failing_export_returns_its_error(
    owner: &EntityOwner,
    scope: &EntityInvocationScope,
    outer_start: OplogIndex,
    after: OplogIndex,
) -> anyhow::Result<OplogIndex> {
    let second_host = owner
        .active
        .entity_instance_host(scope.activation(), Some(owner.metadata.clone()))?;
    let second_hosted = second_host.instantiate_entity().await?;
    let second_start = after.next();
    let second_scope = owner.scope(
        scope.invocation_id().entity(),
        second_start,
        outer_start,
        scope.activation().clone(),
        InvocationExecutionMode::Live,
        (11, 12),
    );
    let caller = owner.caller.clone();
    let expected_error = second_hosted
        .invoke_scoped(second_scope.clone(), caller, move |_, store| {
            Box::pin(async move {
                assert_eq!(store.data().entity_invocation_scope(), Some(&second_scope));
                Err::<(), _>(WorkerExecutorError::runtime(
                    "synthetic entity export failed",
                ))
            })
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            &expected_error,
            WorkerExecutorError::Runtime { details }
                if details.contains("synthetic entity export failed")
        ),
        "{expected_error:?}"
    );
    Ok(second_start)
}

/// Aborting the caller of an entity body during a durable sleep does not cancel the body, which
/// still finishes. Returns the index of its entity call.
async fn transient_caller_cancellation_does_not_cancel_execution(
    owner: &EntityOwner,
    scope: &EntityInvocationScope,
    second_start: OplogIndex,
) -> anyhow::Result<OplogIndex> {
    let owner_oplog = owner.active.execution().oplog();
    let cancellation_host = owner
        .active
        .entity_instance_host(scope.activation(), Some(owner.metadata.clone()))?;
    let cancellation_hosted = cancellation_host.instantiate_entity().await?;
    let cancellation_start = second_start.next();
    let cancellation_scope = owner.scope(
        scope.invocation_id().entity(),
        cancellation_start,
        second_start,
        scope.activation().clone(),
        InvocationExecutionMode::Live,
        (13, 14),
    );
    let (sleep_started, sleep_started_rx) = tokio::sync::oneshot::channel();
    let (completed, completed_rx) = tokio::sync::oneshot::channel();
    let invoked_scope = cancellation_scope.clone();
    let cancellation_caller = Caller::entry(scope.calling_principal().clone());
    let cancellation_oplog = owner_oplog.clone();
    let caller = tokio::spawn(cancellation_hosted.invoke_scoped(
        cancellation_scope,
        cancellation_caller.clone(),
        move |instance, store| {
            Box::pin(async move {
                assert_eq!(store.data().entity_invocation_scope(), Some(&invoked_scope));
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(
                    instance,
                    store,
                    &parsed_agent_id,
                    cancellation_caller.clone(),
                )
                .await?;
                let before_sleep = cancellation_oplog.current_oplog_index().await;
                let _ = sleep_started.send(before_sleep);
                let result = invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    cancellation_caller,
                    "sleep_p3",
                    data_value!(1_u64).value().clone(),
                )
                .await?;
                assert!(matches!(result, AgentInvocationResult::AgentMethod { .. }));
                Ok(CompletionSignal(Some(completed)))
            })
        },
    ));
    let before_sleep = within(CANCEL_WINDOW, "the entity sleep to start", sleep_started_rx)
        .await
        .expect("entity sleep must start")?;
    within(
        CANCEL_WINDOW,
        "the entity durable sleep to append its Start",
        async {
            loop {
                let latest = owner_oplog.current_oplog_index().await;
                if latest > before_sleep {
                    let entries = owner_oplog
                        .read_exact(
                            TEST_READ,
                            before_sleep.next(),
                            u64::from(latest) - u64::from(before_sleep),
                        )
                        .await
                        .unwrap();
                    if entries
                        .values()
                        .any(|entry| matches!(entry, OplogEntry::Start { .. }))
                    {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        },
    )
    .await
    .expect("entity durable sleep must append its Start before caller cancellation");
    assert!(!caller.is_finished());
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    within(
        CANCEL_WINDOW,
        "the caller-independent entity execution to finish",
        completed_rx,
    )
    .await
    .expect("caller-independent entity execution must finish")
    .expect("entity execution must return its completion signal");
    Ok(cancellation_start)
}

/// A panicking export becomes an error of its caller.
async fn transient_body_panic_becomes_an_error(
    owner: &EntityOwner,
    scope: &EntityInvocationScope,
    cancellation_start: OplogIndex,
) -> anyhow::Result<()> {
    let panic_host = owner
        .active
        .entity_instance_host(scope.activation(), Some(owner.metadata.clone()))?;
    let panic_hosted = panic_host.instantiate_entity().await?;
    let panic_start = cancellation_start.next();
    let panic_scope = owner.scope(
        scope.invocation_id().entity(),
        panic_start,
        cancellation_start,
        scope.activation().clone(),
        InvocationExecutionMode::Live,
        (15, 16),
    );
    let invoked_scope = panic_scope.clone();
    let panic_error = panic_hosted
        .invoke_scoped(panic_scope, owner.caller.clone(), move |_, store| {
            Box::pin(async move {
                assert_eq!(store.data().entity_invocation_scope(), Some(&invoked_scope));
                panic!("synthetic entity export panic");
                #[allow(unreachable_code)]
                Ok::<(), WorkerExecutorError>(())
            })
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            &panic_error,
            WorkerExecutorError::Runtime { details } if details.contains("panicked")
        ),
        "{panic_error:?}"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_slots_and_all_live_call_modes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "phase-three-owner"),
        "healthcheck",
    )
    .await?;
    let entity = AgentEntity::Tool(ToolName::try_from("phase-three-tool").unwrap());
    let incapable_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:phase-three-incapable",
            owner.agent.agent_type.clone(),
            ToolName::try_from("phase-three-tool").unwrap(),
            context.account_id,
        )
        .build(),
    );
    let capable_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:phase-three-capable",
            owner.agent.agent_type.clone(),
            ToolName::try_from("phase-three-tool").unwrap(),
            context.account_id,
        )
        .filesystem(FilesystemCapability::Capable)
        .build(),
    );
    let lane = owner.active.execution().lane();
    let root_start = owner
        .active
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let root_id = OwnerInvocationId::Agent(root_start);
    let root = lane.enter_primary(root_start)?;
    let slot = owner.active.entity_slot(&entity);
    let slots = SlotLane {
        owner,
        entity,
        incapable_activation,
        capable_activation,
        lane,
        root_start,
        root_id,
        slot,
    };

    slots_incapable_calls_overlap_in_distinct_stores(&slots).await?;
    let first_start = slots_capable_calls_run_at_once(&slots).await?;
    let panic_start =
        slots_body_panic_keeps_registrations_until_finalized(&slots, first_start).await?;
    slots_capable_async_body_starts_at_its_start(&slots, panic_start).await?;
    slots_dropped_capable_fire_and_forget_body_runs(slots, root, panic_start).await?;

    Ok(())
}

/// The owner, entity, activations, lane, root invocation and slot that every phase of the slot
/// test shares. Every entity call of the test is made beneath the root invocation.
struct SlotLane {
    owner: EntityOwner,
    entity: AgentEntity,
    incapable_activation: Arc<EntityActivation>,
    capable_activation: Arc<EntityActivation>,
    lane: OwnerLane,
    root_start: OplogIndex,
    root_id: OwnerInvocationId,
    slot: Arc<EntitySlot>,
}

impl SlotLane {
    fn live_scope(
        &self,
        start: OplogIndex,
        activation: Arc<EntityActivation>,
    ) -> EntityInvocationScope {
        self.owner.scope(
            &self.entity,
            start,
            self.root_start,
            activation,
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
    }
}

/// Synchronous, asynchronous, and fire-and-forget calls all begin immediately while the primary
/// runs, and same-entity calls use distinct Stores.
async fn slots_incapable_calls_overlap_in_distinct_stores(slots: &SlotLane) -> anyhow::Result<()> {
    let SlotLane {
        owner,
        incapable_activation,
        root_start,
        root_id,
        slot,
        ..
    } = slots;
    let root_start = *root_start;
    let active_agent = &owner.active;
    let owner_metadata = &owner.metadata;
    let overlap_started = Arc::new(tokio::sync::Barrier::new(4));
    let overlap_release = Arc::new(tokio::sync::Barrier::new(4));
    let sync_scope = slots.live_scope(root_start.next(), incapable_activation.clone());
    let sync_started = overlap_started.clone();
    let sync_release = overlap_release.clone();
    let sync = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        sync_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, store| {
            Box::pin(async move {
                let store_address = store as *mut Store<TestWorkerCtx> as usize;
                sync_started.wait().await;
                sync_release.wait().await;
                Ok(store_address)
            })
        },
        std::future::ready,
    )?;
    let async_scope = slots.live_scope(root_start.next().next(), incapable_activation.clone());
    let async_started = overlap_started.clone();
    let async_release = overlap_release.clone();
    let asynchronous = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        async_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::Asynchronous,
        move |_, store| {
            Box::pin(async move {
                let store_address = store as *mut Store<TestWorkerCtx> as usize;
                async_started.wait().await;
                async_release.wait().await;
                Ok(store_address)
            })
        },
        std::future::ready,
    )?;
    let fire_scope = slots.live_scope(
        root_start.next().next().next(),
        incapable_activation.clone(),
    );
    let fire_started = overlap_started.clone();
    let fire_release = overlap_release.clone();
    let fire_and_forget = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        fire_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::FireAndForget,
        move |_, store| {
            Box::pin(async move {
                let store_address = store as *mut Store<TestWorkerCtx> as usize;
                fire_started.wait().await;
                fire_release.wait().await;
                Ok(store_address)
            })
        },
        std::future::ready,
    )?;

    within(
        GATE_TIMEOUT,
        "all filesystem-incapable bodies to overlap",
        overlap_started.wait(),
    )
    .await?;
    assert_eq!(slot.active_invocation_count(), 3);
    assert_eq!(
        active_agent.primary().eviction_class().await,
        None,
        "an owner with active entity Stores must not be evictable"
    );
    assert!(
        !active_agent
            .primary()
            .stop_if_evictable(EvictionClass::WarmRunnable)
            .await,
        "eviction must not stop an owner while any entity Store is active"
    );
    let duplicate_scope = slots.live_scope(root_start.next(), incapable_activation.clone());
    let duplicate = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        duplicate_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, _| Box::pin(async move { Ok(()) }),
        std::future::ready,
    );
    assert!(duplicate.is_err());
    assert_eq!(
        slot.active_invocation_count(),
        3,
        "rejecting a duplicate runtime ID must preserve the original registration"
    );
    assert!(
        slot.charged_linear_memory_bytes() > 0,
        "every resident entity Store must contribute its actual linear-memory charge"
    );
    overlap_release.wait().await;
    let sync_store = sync.await_result(root_id).await?;
    let async_store = asynchronous.await_result(root_id).await?;
    let fire_store = fire_and_forget.join().await?;
    assert_ne!(sync_store, async_store);
    assert_ne!(sync_store, fire_store);
    assert_ne!(async_store, fire_store);
    assert_eq!(slot.active_invocation_count(), 0);
    assert_eq!(slot.charged_linear_memory_bytes(), 0);
    Ok(())
}

/// Two synchronous filesystem-capable calls to the same slot run at once: the owner lane only
/// tracks the call graph and never serializes bodies. Returns the index of the first call.
async fn slots_capable_calls_run_at_once(slots: &SlotLane) -> anyhow::Result<OplogIndex> {
    let SlotLane {
        owner,
        capable_activation,
        lane,
        root_start,
        root_id,
        ..
    } = slots;
    let active_agent = &owner.active;
    let owner_metadata = &owner.metadata;
    let first_start = root_start.next().next().next().next();
    let first_scope = slots.live_scope(first_start, capable_activation.clone());
    let capable_started = Arc::new(tokio::sync::Barrier::new(3));
    let capable_release = Arc::new(tokio::sync::Barrier::new(3));
    let first_started = capable_started.clone();
    let first_release = capable_release.clone();
    let first = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        first_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, store| {
            Box::pin(async move {
                assert_eq!(
                    PreopensHost::get_directories(store.data_mut().durable_ctx_mut())
                        .await
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                        .len(),
                    2,
                    "filesystem-capable entity Stores retain the standard preopens"
                );
                first_started.wait().await;
                first_release.wait().await;
                Ok(())
            })
        },
        std::future::ready,
    )?;
    let second_scope = slots.live_scope(first_start.next(), capable_activation.clone());
    let second_started = capable_started.clone();
    let second_release = capable_release.clone();
    let second = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        second_scope,
        Some(owner_metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, _| {
            Box::pin(async move {
                second_started.wait().await;
                second_release.wait().await;
                Ok(())
            })
        },
        std::future::ready,
    )?;
    within(
        GATE_TIMEOUT,
        "both filesystem-capable bodies to run at once",
        capable_started.wait(),
    )
    .await?;
    assert_eq!(lane.metadata().active_invocation_count, 3);
    capable_release.wait().await;
    first.await_result(root_id).await?;
    second.await_result(root_id).await?;
    assert_eq!(lane.metadata().active_invocation_count, 1);
    Ok(first_start)
}

/// A body panic is converted to a terminal error while the slot registration and the call graph
/// registration remain through the durable outer-terminal finalizer. Returns the index of the
/// panicking call.
async fn slots_body_panic_keeps_registrations_until_finalized(
    slots: &SlotLane,
    first_start: OplogIndex,
) -> anyhow::Result<OplogIndex> {
    let SlotLane {
        owner,
        capable_activation,
        lane,
        root_id,
        slot,
        ..
    } = slots;
    let panic_start = first_start.next().next();
    let panic_scope = slots.live_scope(panic_start, capable_activation.clone());
    let (panic_finalizing, panic_finalizing_rx) = tokio::sync::oneshot::channel();
    let (release_panic_finalizer, release_panic_finalizer_rx) = tokio::sync::oneshot::channel();
    let panicking = owner.active.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        panic_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, _| {
            Box::pin(async move {
                panic!("phase-three entity body panic");
                #[allow(unreachable_code)]
                Ok(())
            })
        },
        move |result| async move {
            assert!(result.is_err());
            let _ = panic_finalizing.send(());
            let _ = release_panic_finalizer_rx.await;
            result
        },
    )?;
    let panic_root = root_id.clone();
    let panic_waiter = tokio::spawn(async move { panicking.await_result(&panic_root).await });
    within(
        GATE_TIMEOUT,
        "a body panic to reach the outer-terminal finalizer",
        panic_finalizing_rx,
    )
    .await??;
    assert_eq!(slot.active_invocation_count(), 1);
    assert_eq!(lane.metadata().active_invocation_count, 2);
    let _ = release_panic_finalizer.send(());
    assert!(panic_waiter.await?.is_err());
    Ok(panic_start)
}

/// A capable asynchronous body starts at its Start, before anything awaits it.
async fn slots_capable_async_body_starts_at_its_start(
    slots: &SlotLane,
    panic_start: OplogIndex,
) -> anyhow::Result<()> {
    let SlotLane {
        owner,
        capable_activation,
        root_id,
        slot,
        ..
    } = slots;
    let async_capable_scope = slots.live_scope(panic_start.next(), capable_activation.clone());
    let (async_started, async_started_rx) = tokio::sync::oneshot::channel();
    let (release_async, release_async_rx) = tokio::sync::oneshot::channel();
    let async_capable = owner.active.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        async_capable_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Asynchronous,
        move |_, _| {
            Box::pin(async move {
                let _ = async_started.send(());
                let _ = release_async_rx.await;
                Ok(())
            })
        },
        std::future::ready,
    )?;
    within(
        GATE_TIMEOUT,
        "a capable asynchronous body to start without an await",
        async_started_rx,
    )
    .await??;
    assert_eq!(slot.active_invocation_count(), 1);
    assert!(slot.charged_linear_memory_bytes() > 0);
    let _ = release_async.send(());
    async_capable.await_result(root_id).await?;
    Ok(())
}

/// A dropped capable fire-and-forget handle does not suppress its body, and the body drops its
/// Store when done.
async fn slots_dropped_capable_fire_and_forget_body_runs(
    slots: SlotLane,
    root: OwnerInvocationRegistration,
    panic_start: OplogIndex,
) -> anyhow::Result<()> {
    let SlotLane {
        owner,
        entity,
        capable_activation,
        root_start,
        root_id,
        slot,
        ..
    } = slots;
    let fire_capable_scope = owner.scope(
        &entity,
        panic_start.next().next(),
        root_start,
        capable_activation,
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    let (fire_started, fire_started_rx) = tokio::sync::oneshot::channel();
    let (fire_completed, fire_completed_rx) = tokio::sync::oneshot::channel();
    let fire_capable = owner.active.start_entity_invocation(
        root_id,
        callers::anonymous(),
        fire_capable_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::FireAndForget,
        move |_, _| {
            Box::pin(async move {
                let _ = fire_started.send(());
                Ok(CompletionSignal(Some(fire_completed)))
            })
        },
        std::future::ready,
    )?;
    drop(fire_capable);
    within(
        GATE_TIMEOUT,
        "a capable fire-and-forget body to start at its Start",
        fire_started_rx,
    )
    .await??;
    within(
        GATE_TIMEOUT,
        "the dropped fire-and-forget handle's body to complete",
        fire_completed_rx,
    )
    .await??;
    drop(root);
    within(
        GATE_TIMEOUT,
        "every completed entity Store to unregister and drop",
        async {
            while slot.active_invocation_count() != 0 {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    assert_eq!(slot.charged_linear_memory_bytes(), 0);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn middleware_and_nested_tool_invocations_use_generic_slots_scopes_and_metadata(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "middleware-owner"),
        "healthcheck",
    )
    .await?;
    let active_agent = &owner.active;
    let common_name = "chain-layer";
    let middleware_entity = AgentEntity::ToolMiddleware(
        ToolMiddlewareName::try_from(common_name).expect("valid middleware name"),
    );
    let tool_name = ToolName::try_from(common_name).expect("valid tool name");
    let tool_entity = AgentEntity::Tool(tool_name.clone());
    let executable = ExecutableTarget::new(component.id, component.revision);
    let middleware_activation = Arc::new(middleware_activation(
        executable.clone(),
        ToolMiddlewareName::try_from(common_name).unwrap(),
    ));
    let tool_activation = Arc::new(
        ToolActivation::new(
            executable,
            "test:nested-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .build(),
    );
    // No guest call makes these staged scopes, so the owner cannot reconstruct them. Owner
    // restart and interrupt of nested entity bodies are covered with real guest tool calls by
    // `owner_restart_and_interrupt_retire_nested_tool_stores_and_reopen_entity_admission`.
    let lane = active_agent.execution().lane();
    let root_start = stage_invocation_started(active_agent).await?;
    let root_id = OwnerInvocationId::Agent(root_start);
    let root = lane.enter_primary(root_start)?;
    let middleware_start = root_start.next();
    let middleware_scope = owner.scope(
        &middleware_entity,
        middleware_start,
        root_start,
        middleware_activation,
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    stage_entity_boundary(active_agent, &middleware_scope).await?;
    let middleware_invocation = middleware_scope.invocation_id().clone();
    let expected_middleware_scope = middleware_scope.clone();
    let nested_parent = OwnerInvocationId::Entity(middleware_invocation.clone());
    let nested_parent_for_body = nested_parent.clone();
    let nested_owner = owner.clone();
    let nested_tool_entity = tool_entity.clone();
    let nested_tool_activation = tool_activation.clone();
    let (nested_started, nested_started_rx) = tokio::sync::oneshot::channel();
    let (release_nested, release_nested_rx) = tokio::sync::oneshot::channel();
    let middleware = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        middleware_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, store| {
            Box::pin(async move {
                assert_eq!(
                    store.data().entity_invocation_scope(),
                    Some(&expected_middleware_scope)
                );
                // The middleware Store records the calls of its core initializer before its body
                // runs, so the nested Start follows them.
                let nested_start = nested_owner
                    .active
                    .execution()
                    .oplog()
                    .current_oplog_index()
                    .await
                    .next();
                let nested_scope = nested_owner.scope(
                    &nested_tool_entity,
                    nested_start,
                    middleware_start,
                    nested_tool_activation,
                    InvocationExecutionMode::Live,
                    LIVE_IDS,
                );
                stage_entity_boundary(&nested_owner.active, &nested_scope).await?;
                let expected_nested_scope = nested_scope.clone();
                let nested = nested_owner.active.start_entity_invocation(
                    nested_parent_for_body.clone(),
                    callers::anonymous(),
                    nested_scope,
                    Some(nested_owner.metadata.clone()),
                    EntityCallMode::Synchronous,
                    move |_, store| {
                        Box::pin(async move {
                            let installed = store
                                .data()
                                .entity_invocation_scope()
                                .expect("nested scope must be installed");
                            assert_eq!(installed, &expected_nested_scope);
                            assert_eq!(installed.parent_start_index(), middleware_start);
                            let _ = nested_started.send(nested_start);
                            let _ = release_nested_rx.await;
                            Ok(())
                        })
                    },
                    std::future::ready,
                )?;
                nested.await_result(&nested_parent_for_body).await
            })
        },
        std::future::ready,
    )?;

    let nested_start = within(
        GATE_TIMEOUT,
        "the nested tool invocation to start",
        nested_started_rx,
    )
    .await??;
    let metadata = active_agent.entity_metadata();
    assert_eq!(metadata.owner_id, owner.id);
    assert!(metadata.accepting_entities);
    assert_eq!(metadata.slots.len(), 2);
    assert!(metadata.slots.iter().any(|slot| {
        slot.entity_id.entity == middleware_entity
            && slot.invocations.len() == 1
            && slot.invocations[0].invocation_id == middleware_invocation
    }));
    assert!(metadata.slots.iter().any(|slot| {
        slot.entity_id.entity == tool_entity
            && slot.invocations.len() == 1
            && slot.invocations[0].invocation_id.start_index() == nested_start
            && slot.invocations[0].executable == tool_activation.executable_opt().cloned()
    }));
    assert!(
        active_agent
            .entity_slot_metadata(&OwnedAgentEntityId {
                owner: owner.id.clone(),
                entity: AgentEntity::Tool(ToolName::try_from("unknown-tool").unwrap()),
            })
            .is_none(),
        "inspection must not create unknown slots"
    );
    assert_eq!(active_agent.entity_metadata().slots.len(), 2);

    release_nested
        .send(())
        .expect("nested tool must wait for its release");
    middleware.await_result(&root_id).await?;
    drop(root);
    settle_staged_invocation(active_agent, root_start).await?;
    within(
        GATE_TIMEOUT,
        "completed Stores to leave only vacant in-memory slots, never durable child status",
        async {
            while active_agent
                .entity_metadata()
                .slots
                .iter()
                .any(|slot| !slot.invocations.is_empty())
            {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn owner_deletion_cancels_entity_bodies_and_fences_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("Clock", "middleware-owner"),
        "healthcheck",
    )
    .await?;
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("chain-layer").expect("valid tool name");
    let tool_entity = AgentEntity::Tool(tool_name.clone());
    let tool_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:nested-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .build(),
    );
    let lane = active_agent.execution().lane();

    let delete_parent_start = stage_invocation_started(active_agent).await?;
    let delete_parent = OwnerInvocationId::Agent(delete_parent_start);
    let delete_parent_permit = lane.enter_primary(delete_parent_start)?;
    let delete_start = delete_parent_start.next();
    let delete_scope = owner.scope(
        &tool_entity,
        delete_start,
        delete_parent_start,
        tool_activation.clone(),
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    stage_entity_boundary(active_agent, &delete_scope).await?;
    let (delete_body_started, delete_body_started_rx) = tokio::sync::oneshot::channel();
    let deleting = active_agent.start_entity_invocation(
        delete_parent,
        callers::anonymous(),
        delete_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::FireAndForget,
        move |_, _| {
            Box::pin(async move {
                let _ = delete_body_started.send(());
                std::future::pending::<Result<(), WorkerExecutorError>>().await
            })
        },
        std::future::ready,
    )?;
    within(
        GATE_TIMEOUT,
        "the entity body to start before owner deletion",
        delete_body_started_rx,
    )
    .await??;
    assert!(
        !active_agent.primary().stop_if_idle().await,
        "automatic owner unload must not detach an active entity body"
    );
    assert!(active_agent.entity_metadata().accepting_entities);
    drop(delete_parent_permit);

    executor.delete_worker(&owner.id).await?;
    let deletion_error = deleting
        .join()
        .await
        .expect_err("owner deletion must cancel active entity bodies");
    assert!(matches!(
        deletion_error,
        WorkerExecutorError::Interrupted { .. }
    ));
    assert!(!active_agent.entity_metadata().accepting_entities);
    let rejected_scope = owner.scope(
        &tool_entity,
        delete_start.next(),
        delete_start,
        tool_activation,
        InvocationExecutionMode::Live,
        LIVE_IDS,
    );
    let rejected = active_agent.start_entity_invocation(
        OwnerInvocationId::Entity(
            EntityInvocationId::new(
                OwnedAgentEntityId {
                    owner: owner.id.clone(),
                    entity: tool_entity,
                },
                delete_start,
            )
            .expect("valid rejected invocation id"),
        ),
        callers::anonymous(),
        rejected_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        |_, _| Box::pin(async { Ok(()) }),
        std::future::ready,
    );
    let rejection_error = match rejected {
        Ok(_) => panic!("deleted owner must reject new entity bodies"),
        Err(error) => error,
    };
    assert!(
        matches!(
            &rejection_error,
            WorkerExecutorError::Runtime { details } if details.contains("fenced")
        ),
        "{rejection_error:?}"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_filesystem_streams_share_root_and_run_beside_executor_inspection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("FileSystem", "entity-filesystem-owner"),
        "run_directories",
    )
    .await?;
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("filesystem-stream-tool").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());
    let caller = owner.caller.clone();
    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:filesystem-stream-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .filesystem(FilesystemCapability::Capable)
        .build(),
    );
    let lane = active_agent.execution().lane();
    let root_start = active_agent
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let root_id = OwnerInvocationId::Agent(root_start);
    let root = lane.enter_primary(root_start)?;
    let scope = owner
        .scope(
            &entity,
            root_start.next(),
            root_start,
            activation,
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(active_agent.primary().get_wallet_cards().await?);
    let (body_started, body_started_rx) = tokio::sync::oneshot::channel();
    let (release_body, release_body_rx) = tokio::sync::oneshot::channel();
    let body = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(instance, store, &parsed_agent_id, caller.clone()).await?;
                let result = invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    caller,
                    "write_zeroes_to_file_via_stream",
                    data_value!("/entity-stream.bin", 131_072_u64)
                        .value()
                        .clone(),
                )
                .await?;
                assert!(matches!(result, AgentInvocationResult::AgentMethod { .. }));
                let _ = body_started.send(());
                let _ = release_body_rx.await;
                Ok(())
            })
        },
        std::future::ready,
    )?;
    within(
        GATE_TIMEOUT,
        "the filesystem-capable entity body to start",
        body_started_rx,
    )
    .await??;

    // The inspection runs while the capable entity body holds the lane, and sees what it wrote
    // in the owner's root.
    let contents = within(
        GATE_TIMEOUT,
        "executor filesystem inspection beside a capable entity body",
        executor.get_file_contents(&owner.id, "/entity-stream.bin"),
    )
    .await??;
    assert_eq!(contents.len(), 131_072);
    assert!(contents.iter().all(|byte| *byte == 0));

    let _ = release_body.send(());
    body.await_result(&root_id).await?;
    drop(root);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn filesystem_capable_entity_stream_replays_on_owner_filesystem(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("FileSystem", "entity-filesystem-replay-owner"),
        "run_directories",
    )
    .await?;
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("filesystem-replay-tool").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());
    let caller = owner.caller.clone();
    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:filesystem-replay-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .filesystem(FilesystemCapability::Capable)
        .build(),
    );
    let lane = active_agent.execution().lane();
    let parent_start = stage_invocation_started(active_agent).await?;
    let entity_start = parent_start.next();
    let parent_id = OwnerInvocationId::Agent(parent_start);

    let primary = lane.enter_primary(parent_start)?;
    let authority_wallet = active_agent.primary().get_wallet_cards().await?;
    let live_scope = owner
        .scope(
            &entity,
            entity_start,
            parent_start,
            activation.clone(),
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(authority_wallet.clone());
    stage_entity_boundary(active_agent, &live_scope).await?;
    let live_caller = caller.clone();
    let live = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        live_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(instance, store, &parsed_agent_id, live_caller.clone()).await?;
                invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    live_caller.clone(),
                    "write_zeroes_to_file_via_stream",
                    data_value!("/entity-replayed-stream.bin", 1024_u64)
                        .value()
                        .clone(),
                )
                .await?;
                invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    live_caller,
                    "read_file",
                    data_value!("/entity-replayed-stream.bin").value().clone(),
                )
                .await
            })
        },
        std::future::ready,
    )?;
    let live_result = live.await_result(&parent_id).await?;
    finish_entity_boundary(active_agent, entity_start).await?;
    drop(primary);
    active_agent
        .execution()
        .commit(CommitLevel::Always)
        .await
        .unwrap();

    install_replay(&owner, parent_start, None).await?;

    let replay_claim = claim_replay(&owner, parent_start, entity_start).await?;
    let replay_scope = owner
        .scope(
            &entity,
            entity_start,
            parent_start,
            activation,
            InvocationExecutionMode::ReplayingCompleted,
            REPLAY_IDS,
        )
        .with_authority_wallet(authority_wallet);
    let replay = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        replay_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(instance, store, &parsed_agent_id, caller.clone()).await?;
                invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    caller.clone(),
                    "write_zeroes_to_file_via_stream",
                    data_value!("/entity-replayed-stream.bin", 1024_u64)
                        .value()
                        .clone(),
                )
                .await?;
                invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    caller,
                    "read_file",
                    data_value!("/entity-replayed-stream.bin").value().clone(),
                )
                .await
            })
        },
        std::future::ready,
    )?;
    let replay_result = replay.await_result(&parent_id).await?;
    replay_claim.settle().await?;
    settle_staged_invocation(active_agent, parent_start).await?;

    assert!(live_result.replay_equivalent(&replay_result));
    let replayed_contents = executor
        .get_file_contents(&owner.id, "/entity-replayed-stream.bin")
        .await?;
    assert_eq!(
        replayed_contents.len(),
        1024,
        "replaying the entity body must retain its stream-written local effect"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_provisioning_is_lane_scoped_idempotent_and_conflict_checked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent = agent_key!("FileSystem", "entity-provision-owner");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "run_directories", data_value!())
        .await?;

    let initial_contents = b"entity activation contents".to_vec();
    let conflicting_contents = b"conflicting activation contents".to_vec();
    let initial_hash = deps
        .initial_agent_files_service
        .put_if_not_exists(
            context.default_environment_id,
            initial_contents
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await?;
    let conflicting_hash = deps
        .initial_agent_files_service
        .put_if_not_exists(
            context.default_environment_id,
            conflicting_contents
                .clone()
                .map_error(widen_infallible::<anyhow::Error>)
                .map_item(|item| item.map_err(widen_infallible::<anyhow::Error>)),
        )
        .await?;
    let provision_path =
        AgentFilePath::from_abs_str("/entity-provisioned.txt").map_err(anyhow::Error::msg)?;
    let provisioned_file = InitialAgentFile {
        content_hash: initial_hash,
        path: provision_path.clone(),
        permissions: AgentFilePermissions::ReadWrite,
        size: initial_contents.len() as u64,
    };
    let conflicting_file = InitialAgentFile {
        content_hash: conflicting_hash,
        path: provision_path,
        permissions: AgentFilePermissions::ReadWrite,
        size: conflicting_contents.len() as u64,
    };

    // The initial files are stored between the warm-up call and the owner lookup, so
    // `EntityOwner::start` is not used.
    let active = executor
        .active_agent(&worker_id)
        .await
        .expect("owner must be active");
    let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
    let owner = EntityOwner {
        caller: callers::agent(worker_id.agent_id, agent.agent_type.clone()),
        agent,
        id: worker_id,
        active,
        metadata,
    };
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("provisioning-tool").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());
    let caller = owner.caller.clone();
    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:provisioning-tool",
            owner.agent.agent_type.clone(),
            tool_name.clone(),
            context.account_id,
        )
        .filesystem(FilesystemCapability::Capable)
        .provision(ToolProvisionConfig {
            files: vec![provisioned_file],
            ..ToolProvisionConfig::default()
        })
        .build(),
    );
    let conflicting_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:provisioning-tool-conflict",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .filesystem(FilesystemCapability::Capable)
        .provision(ToolProvisionConfig {
            files: vec![conflicting_file],
            ..ToolProvisionConfig::default()
        })
        .build(),
    );
    let lane = active_agent.execution().lane();
    let root_start = active_agent
        .execution()
        .oplog()
        .current_oplog_index()
        .await
        .next();
    let root_id = OwnerInvocationId::Agent(root_start);
    let root = lane.enter_primary(root_start)?;
    let authority_wallet = active_agent.primary().get_wallet_cards().await?;

    let first_scope = owner
        .scope(
            &entity,
            root_start.next(),
            root_start,
            activation.clone(),
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(authority_wallet.clone());
    let first = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        first_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let parsed_agent_id = store
                    .data()
                    .parsed_agent_id()
                    .expect("entity context keeps the owner routing identity");
                initialize_entity(instance, store, &parsed_agent_id, caller.clone()).await?;
                let result = invoke_entity_method(
                    instance,
                    store,
                    &parsed_agent_id,
                    caller,
                    "write_file",
                    data_value!("/entity-provisioned.txt", "modified by first invocation")
                        .value()
                        .clone(),
                )
                .await?;
                assert!(matches!(result, AgentInvocationResult::AgentMethod { .. }));
                Ok(())
            })
        },
        std::future::ready,
    )?;
    first.await_result(&root_id).await?;

    let second_scope = owner
        .scope(
            &entity,
            root_start.next().next(),
            root_start,
            activation,
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(authority_wallet.clone());
    let second = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        second_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, _| Box::pin(async move { Ok(()) }),
        std::future::ready,
    )?;
    second.await_result(&root_id).await?;

    let conflict_scope = owner
        .scope(
            &entity,
            root_start.next().next().next(),
            root_start,
            conflicting_activation,
            InvocationExecutionMode::Live,
            LIVE_IDS,
        )
        .with_authority_wallet(authority_wallet);
    let conflicting = active_agent.start_entity_invocation(
        root_id.clone(),
        callers::anonymous(),
        conflict_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_, _| {
            Box::pin(async move {
                panic!("a conflicting activation must fail before invoking its export");
                #[allow(unreachable_code)]
                Ok(())
            })
        },
        std::future::ready,
    )?;
    let conflict = conflicting.await_result(&root_id).await;
    assert!(
        conflict
            .unwrap_err()
            .to_string()
            .contains("conflicting owner filesystem provision declarations")
    );

    drop(root);
    let contents = executor
        .get_file_contents(&owner.id, "/entity-provisioned.txt")
        .await?;
    assert_eq!(contents, "modified by first invocation");
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_secret_policy_denies_unreadable_owner_secret(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = start_secret_policy_executor(last_unique_id, deps, agent_sdk_rust).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("ConfigAgent", "entity-secret-owner"),
        "echo_local_config",
    )
    .await?;
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("restricted-secret-tool").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());
    // An empty readable scope must stop the entity at config resolution: the owner has valid
    // secrets and the executable knows their declarations, but no opaque handle may be minted for
    // this invocation.
    let activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:restricted-secret-tool",
            owner.agent.agent_type.clone(),
            tool_name.clone(),
            context.account_id,
        )
        .secret_keys(
            SecretKeyScope::Keys(BTreeSet::new()),
            SecretKeyScope::Keys(BTreeSet::new()),
        )
        .build(),
    );
    let expected_secret = encode_graph(&SchemaGraph::anonymous(SchemaType::secret(
        Default::default(),
    )))?;
    let replay_expected_secret = expected_secret.clone();
    let before_denial = active_agent.execution().oplog().current_oplog_index().await;
    run_synchronous_entity_invocation(
        active_agent,
        owner.metadata.clone(),
        &owner.id,
        &entity,
        activation.clone(),
        move |_instance, store, _principal| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                let denied =
                    AgentHost::get_config_value(ctx, vec!["secret".to_string()], expected_secret)
                        .await?;
                assert!(matches!(denied, Err(ConfigValueError::PermissionDenied)));
                GolemApiHost::generate_idempotency_key(ctx).await?;
                Ok(())
            })
        },
    )
    .await?;
    let (_, denial_entries) = owner_entries(&owner, before_denial).await;
    let config_start = start_of(&denial_entries, HostFunctionName::GolemAgentGetConfigValue)
        .expect("an unreadable secret config denial must have a durable Start");
    assert!(
        end_of(&denial_entries, config_start).is_some(),
        "an unreadable secret config denial must be a completed durable call"
    );
    let config_entity_start = denial_entries
        .values()
        .find_map(|entry| match entry {
            OplogEntry::Start {
                function_name,
                parent_start_index,
                ..
            } if *function_name == HostFunctionName::GolemAgentGetConfigValue => {
                *parent_start_index
            }
            _ => None,
        })
        .expect("the config denial must belong to the entity invocation");

    // A completed denial remains authoritative even when the occurrence now permits the key.
    // Completed replay must not consult current occurrence or wallet authority.
    let permissive_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:restricted-secret-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .secret_keys(SecretKeyScope::All, SecretKeyScope::All)
        .build(),
    );
    let denial_invocation = before_denial.next();
    install_replay(&owner, denial_invocation, None).await?;
    let config_parent_id = OwnerInvocationId::Agent(denial_invocation);
    let replay_claim = claim_replay(&owner, denial_invocation, config_entity_start).await?;
    let replay = active_agent.start_entity_invocation(
        config_parent_id.clone(),
        callers::anonymous(),
        owner.scope(
            &entity,
            config_entity_start,
            denial_invocation,
            permissive_activation,
            InvocationExecutionMode::ReplayingCompleted,
            REPLAY_IDS,
        ),
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |_instance, store| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                let recorded = AgentHost::get_config_value(
                    ctx,
                    vec!["secret".to_string()],
                    replay_expected_secret,
                )
                .await?;
                GolemApiHost::generate_idempotency_key(ctx).await?;
                Ok(recorded)
            })
        },
        std::future::ready,
    )?;
    let recorded = replay.await_result(&config_parent_id).await?;
    replay_claim.settle().await?;
    assert!(
        matches!(recorded, Err(ConfigValueError::PermissionDenied)),
        "completed config denial must replay without consulting a newly permissive policy: {recorded:?}"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_secret_policy_denies_unrevealable_owner_secret_at_reveal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = start_secret_policy_executor(last_unique_id, deps, agent_sdk_rust).await?;
    let owner = EntityOwner::start(
        &executor,
        &component,
        agent_key!("ConfigAgent", "entity-secret-reveal-owner"),
        "echo_local_config",
    )
    .await?;
    let active_agent = &owner.active;
    let tool_name = ToolName::try_from("restricted-secret-tool").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());

    // Reading and revealing are separate permissions. This activation may resolve both owner
    // secrets into opaque handles, but the empty revealable scope must reject the guest method
    // when it tries to extract their values.
    let reveal_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:restricted-secret-tool",
            owner.agent.agent_type.clone(),
            tool_name,
            context.account_id,
        )
        .secret_keys(
            SecretKeyScope::Keys(BTreeSet::from([
                CanonicalAgentSecretPath(vec!["secret".to_string()]),
                CanonicalAgentSecretPath(vec!["nested".to_string(), "nestedSecret".to_string()]),
            ])),
            SecretKeyScope::Keys(BTreeSet::new()),
        )
        .build(),
    );
    let config_loaded = Arc::new(AtomicBool::new(false));
    let config_loaded_in_call = config_loaded.clone();
    let expected_secret = encode_graph(&SchemaGraph::anonymous(SchemaType::secret(
        Default::default(),
    )))?;
    let replay_expected_secret = expected_secret.clone();
    let completed_replay_expected_secret = expected_secret.clone();
    let before_reveal_denial = active_agent.execution().oplog().current_oplog_index().await;
    let reveal_result = run_synchronous_entity_invocation(
        active_agent,
        owner.metadata.clone(),
        &owner.id,
        &entity,
        reveal_activation.clone(),
        move |instance, store, _principal| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                let encoded =
                    AgentHost::get_config_value(ctx, vec!["secret".to_string()], expected_secret)
                        .await?
                        .map_err(|error| WorkerExecutorError::runtime(format!("{error:?}")))?;
                let decoded = decode_value_with(encoded, ctx)
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                let SchemaValue::Secret(snapshot) = decoded else {
                    return Err(WorkerExecutorError::runtime(
                        "secret config did not produce an opaque handle",
                    ));
                };
                config_loaded_in_call.store(true, Ordering::SeqCst);
                initialize_scoped_entity(instance, store).await?;
                let denied = reveal_entity_secret(instance, store, snapshot).await?;
                assert_eq!(
                    denied,
                    Err("SecretError::Unavailable(\"Entity invocation is not allowed to reveal secret config key secret\")".to_string()),
                    "empty reveal scope must deny plaintext"
                );
                GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut()).await?;
                Ok(())
            })
        },
    )
    .await;
    reveal_result?;
    assert!(
        config_loaded.load(Ordering::SeqCst),
        "readable secret handles must load successfully before reveal policy rejects them"
    );
    let (after_reveal_denial, reveal_entries) = owner_entries(&owner, before_reveal_denial).await;
    let reveal_start = start_of(&reveal_entries, HostFunctionName::GolemSecretsReveal)
        .expect("a secret reveal policy denial must have a durable Start");
    let entity_start = reveal_entries
        .iter()
        .find_map(|(_index, entry)| match entry {
            OplogEntry::Start {
                function_name,
                parent_start_index,
                ..
            } if *function_name == HostFunctionName::GolemAgentGetConfigValue => {
                *parent_start_index
            }
            _ => None,
        })
        .expect("the secret config call must belong to the entity invocation");
    let reveal_end = end_of(&reveal_entries, reveal_start)
        .expect("a secret reveal policy denial must have a durable End");

    // The recorded denial also remains authoritative when this occurrence is changed to permit
    // reveal. Replaying the completed result must not ask current policy or wallet authority.
    let permissive_activation = Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:restricted-secret-tool",
            owner.agent.agent_type.clone(),
            ToolName::try_from("restricted-secret-tool").unwrap(),
            context.account_id,
        )
        .secret_keys(SecretKeyScope::All, SecretKeyScope::All)
        .build(),
    );
    let reveal_invocation = before_reveal_denial.next();
    install_replay(&owner, reveal_invocation, None).await?;
    let parent_id = OwnerInvocationId::Agent(reveal_invocation);
    let replay_claim = claim_replay(&owner, reveal_invocation, entity_start).await?;
    let replay = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        owner.scope(
            &entity,
            entity_start,
            reveal_invocation,
            permissive_activation.clone(),
            InvocationExecutionMode::ReplayingCompleted,
            REPLAY_IDS,
        ),
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                let encoded = AgentHost::get_config_value(
                    ctx,
                    vec!["secret".to_string()],
                    completed_replay_expected_secret,
                )
                .await?
                .map_err(|error| WorkerExecutorError::runtime(format!("{error:?}")))?;
                let decoded = decode_value_with(encoded, ctx)
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                let SchemaValue::Secret(snapshot) = decoded else {
                    return Err(WorkerExecutorError::runtime(
                        "replayed secret config did not produce an opaque handle",
                    ));
                };
                initialize_scoped_entity(instance, store).await?;
                let recorded = reveal_entity_secret(instance, store, snapshot).await?;
                GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut()).await?;
                Ok(recorded)
            })
        },
        std::future::ready,
    )?;
    let recorded = replay.await_result(&parent_id).await?;
    replay_claim.settle().await?;
    assert_eq!(
        recorded,
        Err(
            "SecretError::Unavailable(\"Entity invocation is not allowed to reveal secret config key secret\")"
                .to_string()
        ),
        "completed reveal denial must replay without consulting a newly permissive policy"
    );
    install_replay(
        &owner,
        reveal_invocation,
        Some(reveal_end..=after_reveal_denial),
    )
    .await?;
    let replay_claim = claim_replay(&owner, reveal_invocation, entity_start).await?;
    // This scope records the caller as the bare agent principal.
    let replay_scope = EntityInvocationScope::new(
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner.id.clone(),
                entity: entity.clone(),
            },
            entity_start,
        )
        .unwrap(),
        reveal_invocation,
        reveal_activation,
        callers::agent_principal(owner.id.agent_id, owner.agent.agent_type.clone()),
        InvocationExecutionMode::ReplayingIncomplete,
        InvocationId(Uuid::from_u128(17)),
        false,
        InvocationId(Uuid::from_u128(18)),
    )
    .unwrap();
    let replay_parent_id = parent_id.clone();
    let replay = active_agent.start_entity_invocation(
        parent_id.clone(),
        callers::anonymous(),
        replay_scope,
        Some(owner.metadata.clone()),
        EntityCallMode::Synchronous,
        move |instance, store| {
            Box::pin(async move {
                let ctx = store.data_mut().durable_ctx_mut();
                ctx.test_install_entity_tool_operation(
                    replay_parent_id,
                    EntityCallMode::Synchronous,
                )?;
                let encoded = AgentHost::get_config_value(
                    ctx,
                    vec!["secret".to_string()],
                    replay_expected_secret,
                )
                .await?
                .map_err(|error| WorkerExecutorError::runtime(format!("{error:?}")))?;
                let decoded = decode_value_with(encoded, ctx)
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                let SchemaValue::Secret(snapshot) = decoded else {
                    return Err(WorkerExecutorError::runtime(
                        "replayed secret config did not produce an opaque handle",
                    ));
                };
                initialize_scoped_entity(instance, store).await?;
                let repaired = reveal_entity_secret(instance, store, snapshot).await?;
                GolemApiHost::generate_idempotency_key(store.data_mut().durable_ctx_mut()).await?;
                Ok(repaired)
            })
        },
        std::future::ready,
    )?;
    assert_eq!(
        replay.await_result(&parent_id).await?,
        Err(
            "SecretError::Unavailable(\"Entity invocation is not allowed to reveal secret config key secret\")"
                .to_string()
        ),
        "a Start-only reveal repair must rerun occurrence and wallet authorization"
    );
    replay_claim.settle().await?;
    Ok(())
}

/// Starts an executor whose default environment has the two secrets that `ConfigAgent`
/// declares, and stores `agent_sdk_rust` with the owner config of `ConfigAgent`.
async fn start_secret_policy_executor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<ExecutorTest> {
    let context = TestContext::new(last_unique_id);
    let environment_id = context.default_environment_id;
    // Inject deterministic backing values for the two secret declarations in ConfigAgent. The
    // entity policy controls whether the guest receives opaque handles and, independently,
    // whether those handles can reveal these values.
    let secret = owner_secret(
        environment_id,
        AgentSecretId::new(),
        CanonicalAgentSecretPath(vec!["secret".to_string()]),
        "owner-secret".to_string(),
    )?;
    let nested_secret = owner_secret(
        environment_id,
        AgentSecretId::new(),
        CanonicalAgentSecretPath(vec!["nested".to_string(), "nestedSecret".to_string()]),
        42_i32,
    )?;
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    environment_state.set_agent_secret(secret);
    environment_state.set_agent_secret(nested_secret);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;
    let component = executor
        .component_dep(&environment_id, agent_sdk_rust)
        .with_agent_config("ConfigAgent", owner_config_entries())
        .store()
        .await?;
    Ok(ExecutorTest {
        context,
        executor,
        component,
    })
}

/// One config read of the entity agent config test: the config keys the activation may read,
/// the key read, the type the read expects, and whether the read is allowed.
#[derive(Clone)]
struct ConfigReadCase {
    readable: ConfigKeyScope,
    key: &'static str,
    expected_type: SchemaType,
    allowed: bool,
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn entity_agent_config_uses_owner_component_declarations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    // Keep the declaring owner and the executable tool in separate components so consulting the
    // wrong component metadata cannot accidentally produce the expected value.
    let owner_component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .with_agent_config("LocalConfigAgent", owner_config_entries())
        .store()
        .await?;
    let entity_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let lower_entity_component = entity_component.clone();
    let entity_component = executor
        .update_component(&entity_component.id, &host_api_tests.wasm_name)
        .await?;
    let entity_component = executor
        .update_component(&entity_component.id, &host_api_tests.wasm_name)
        .await?;
    assert_ne!(owner_component.id, entity_component.id);
    assert_ne!(owner_component.revision, entity_component.revision);
    // Establish that the owner declaration and configured value are valid through the public DSL
    // before asking the separate entity Store to resolve that same owner-scoped value.
    let owner = EntityOwner::start(
        &executor,
        &owner_component,
        agent_key!("LocalConfigAgent", "entity-owner-config"),
        "echo_local_config",
    )
    .await?;
    let owner_update = executor
        .update_component(&owner_component.id, &agent_sdk_rust.wasm_name)
        .await?;
    assert!(lower_entity_component.revision < owner_update.revision);
    assert!(entity_component.revision > owner_update.revision);
    let target_revision = owner_update.revision;
    let tool_name = ToolName::try_from("owner-config-reader").unwrap();
    let entity = AgentEntity::Tool(tool_name.clone());
    let expected_owner_component_id = owner_component.id;
    let expected_owner_component_revision = owner_component.revision;
    let expected_entity_component_id = entity_component.id;
    let foo_path = CanonicalAgentConfigPath(vec!["foo".to_string()]);
    let cases = [
        ConfigReadCase {
            readable: ConfigKeyScope::All,
            key: "foo",
            expected_type: SchemaType::s32(),
            allowed: true,
        },
        ConfigReadCase {
            readable: ConfigKeyScope::Keys(BTreeSet::from([foo_path.clone()])),
            key: "foo",
            expected_type: SchemaType::s32(),
            allowed: true,
        },
        ConfigReadCase {
            readable: ConfigKeyScope::Keys(BTreeSet::from([foo_path])),
            key: "bar",
            expected_type: SchemaType::string(),
            allowed: false,
        },
        ConfigReadCase {
            readable: ConfigKeyScope::Keys(BTreeSet::new()),
            key: "foo",
            expected_type: SchemaType::s32(),
            allowed: false,
        },
    ];
    for entity_component in [lower_entity_component, entity_component] {
        let expected_entity_component_revision = entity_component.revision;
        for ConfigReadCase {
            readable,
            key,
            expected_type,
            allowed,
        } in cases.clone()
        {
            let outage = outage.clone();
            let activation = Arc::new(
                ToolActivation::new(
                    ExecutableTarget::new(entity_component.id, entity_component.revision),
                    "test:owner-config-reader",
                    owner.agent.agent_type.clone(),
                    tool_name.clone(),
                    context.account_id,
                )
                .config_keys(readable)
                .build(),
            );
            let expected = encode_graph(&SchemaGraph::anonymous(expected_type))?;
            let key = key.to_string();
            // The executable deliberately has no LocalConfigAgent declaration. These lookups prove
            // both declaration ownership and binding-policy narrowing against creation overrides.
            run_synchronous_entity_invocation(
            &owner.active,
            owner.metadata.clone(),
            &owner.id,
            &entity,
            activation,
            move |_instance, store, _principal| {
                Box::pin(async move {
                    let ctx = store.data_mut().durable_ctx_mut();
                    let scope_before = ctx.entity_invocation_scope().unwrap().clone();
                    let (_, historical_before, canonical_before, _) = ctx.test_replay_application_state();
                    let fetches_before = outage.metadata_fetches();
                    ctx.test_stage_replay_applications(vec![
                        TestReplayEvent::UpdateReplayed {
                            new_revision: target_revision,
                        },
                    ])?;
                    ctx.process_pending_replay_events().await?;
                    assert!(ctx.test_replay_application_state().0.is_empty(), "Entity must not prepare an owner revision update");
                    assert_eq!(
                        store.data().require_component_metadata()?.id,
                        expected_entity_component_id
                    );
                    assert_eq!(
                        store.data().require_component_metadata()?.revision,
                        expected_entity_component_revision
                    );
                    assert_eq!(
                        store.data().durable_ctx().require_owner_component_metadata()?.id,
                        expected_owner_component_id
                    );
                    assert_eq!(
                        store
                            .data()
                            .durable_ctx()
                            .require_owner_component_metadata()?
                            .revision,
                        expected_owner_component_revision
                    );

                    let config = AgentHost::get_config_value(
                        store.data_mut().durable_ctx_mut(),
                        vec![key.clone()],
                        expected,
                    )
                    .await?;
                    assert_eq!(
                        config.is_ok(),
                        allowed,
                        "unexpected policy result for {key}"
                    );
                    if let Ok(config) = config {
                        let config = decode_value(&config)
                            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                        assert_eq!(config, 7_i32.to_value());
                    }

                    let agent_type = store
                        .run_concurrent(async |accessor| {
                            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
                            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as AgentHostWithStore<TestWorkerCtx>>::get_agent_type(
                                &accessor,
                                "LocalConfigAgent".to_string(),
                            )
                            .await
                        })
                        .await
                        .map_err(anyhow::Error::from)??;
                    assert!(agent_type.is_some());
                    let ctx = store.data().durable_ctx();
                    assert_eq!(ctx.entity_invocation_scope().unwrap(), &scope_before,
                        "activation and recorded authority wallet must remain pinned");
                    let (_, historical, canonical, _) = ctx.test_replay_application_state();
                    assert_eq!((historical, canonical), (historical_before, canonical_before));
                    assert_eq!(outage.metadata_fetches(), fetches_before,
                        "Entity must not fetch update metadata or start initial-file preparation");
                    Ok(())
                })
            },
        )
        .await?;
        }
    }
    Ok(())
}

async fn self_wallet(store: &mut Store<TestWorkerCtx>) -> anyhow::Result<Vec<WalletCard>> {
    let cards = store
        .run_concurrent(async |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as wallet::HostWithStore<TestWorkerCtx>>::self_wallet(&accessor)
                .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(cards)
}

async fn derive_from_wallet(
    store: &mut Store<TestWorkerCtx>,
    lower_positive: types::PatternGrant,
) -> anyhow::Result<Result<types::PersistentCard, types::PermissionError>> {
    let derived = store
        .run_concurrent(async move |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as derive::HostWithStore<TestWorkerCtx>>::derive_from_wallet(
                &accessor,
                vec![lower_positive],
                vec![],
                vec![],
                vec![],
                None,
            )
            .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(derived)
}

async fn derive_scope(
    store: &mut Store<TestWorkerCtx>,
    parents: Vec<Resource<PermissionCardHandleRep>>,
    lower_positive: types::PatternGrant,
) -> anyhow::Result<Result<Resource<PermissionCardHandleRep>, types::PermissionError>> {
    let derived = store
        .run_concurrent(async move |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as derive::HostWithStore<TestWorkerCtx>>::derive_scope(
                &accessor,
                parents,
                vec![lower_positive],
                vec![],
                vec![],
                vec![],
            )
            .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(derived)
}

async fn install_card(
    store: &mut Store<TestWorkerCtx>,
    card: Resource<PermissionCardHandleRep>,
    target: types::Holder,
) -> anyhow::Result<Result<(), types::PermissionError>> {
    let installed = store
        .run_concurrent(async move |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as wallet::HostWithStore<TestWorkerCtx>>::install_card(
                &accessor, card, target,
            )
            .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(installed)
}

async fn self_version(
    store: &mut Store<TestWorkerCtx>,
) -> anyhow::Result<types::WalletVersionToken> {
    let version = store
        .run_concurrent(async |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as wallet::HostWithStore<TestWorkerCtx>>::self_version(&accessor)
                .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(version)
}

async fn handle_card_id(
    store: &mut Store<TestWorkerCtx>,
    handle: &Resource<PermissionCardHandleRep>,
) -> anyhow::Result<types::CardId> {
    let rep = handle.rep();
    let id = store
        .run_concurrent(async move |accessor| {
            let accessor = accessor.with_getter(|ctx| ctx.durable_ctx_mut());
            <HasSelf<DurableWorkerCtx<TestWorkerCtx>> as types::HostWithStore<TestWorkerCtx>>::id(
                &accessor,
                Resource::new_borrow(rep),
            )
            .await
        })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(id)
}

fn wallet_card_handle(card: &WalletCard) -> &Resource<PermissionCardHandleRep> {
    match card {
        WalletCard::Concrete(handle) | WalletCard::Template(handle) | WalletCard::Scope(handle) => {
            handle
        }
    }
}

fn into_wallet_card_handle(card: WalletCard) -> Resource<PermissionCardHandleRep> {
    match card {
        WalletCard::Concrete(handle) | WalletCard::Template(handle) | WalletCard::Scope(handle) => {
            handle
        }
    }
}
