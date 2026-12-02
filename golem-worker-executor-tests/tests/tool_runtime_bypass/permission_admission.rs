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

//! Tool permission admission for middleware `Underlying` calls. The
//! `runtime-bypass-permission` universal middleware rewrites `permission-probe` calls according
//! to the outer path argument (see the fixture source), and reports the inner outcome as its
//! result: `ok:<leaf result>`, `denied`, or `error:<detail>`.

use super::{
    ENTITY_INVOKE, EffectServer, MIDDLEWARE_COMPONENT_NAME, MiddlewareChain, deployment_state,
    install_chain, start_effect_server, store_middleware_chain,
};
use crate::Tracing;
use anyhow::Context;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, ExternalToolInvocation, InvocationRejectionReason, InvocationStart,
    invocation_session_result,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::application::ApplicationName;
use golem_common::model::card::owner::{PolymorphicToolOwnerPattern, ToolOwnerPattern};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    CardId, CardManagedByRuntimeDerived, ClassPermissionPattern, PermissionPattern,
    PolymorphicCard, PolymorphicClassPermissionPattern, PolymorphicPermissionPattern, ScopeCard,
    StoredCard, ToolResourcePattern, ToolVerb,
};
use golem_common::model::component::{ComponentDto, ComponentName};
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::payload::types::SerializableToolRpcError;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex, PublicQueuedCardEvent,
};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentFingerprint, AgentInvocationResult, AgentStatus, IdempotencyKey, InterruptKind,
    InvocationRequestKey, OwnedAgentId, PromiseId, ScheduleId, ScheduledAction, ShardAssignment,
    ShardId, Timestamp,
};
use golem_common::schema::tool::Tool;
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_common::serialization::deserialize;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::invocation_error::{InvocationError, InvocationErrorExt};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until, spin_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::card::{CardService, CardState, RuntimeCardCreation};
use golem_worker_executor::storage::scheduler::{
    ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::id_target;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestCardService, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_runtime_bypass_owner")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_runtime_bypass_provider")]
    PrecompiledComponent
);

const OWNER_AGENT_TYPE: &str = "ToolRuntimeBypassOwner";
const PERMISSION_PROBE: &str = "permission-probe";
const PERMISSION_MIDDLEWARE: &str = "runtime-bypass-permission";

/// How often [`wait_for_effect`] reads the recorded effects again.
const EFFECT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How long a test waits for a call that a promise checkpoint held to settle.
const HELD_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The lease with which a test claims the due wakes from the scheduler storage.
const WAKE_CLAIM_LEASE: Duration = Duration::from_secs(60);
/// How far in the future the scheduled invocation is due.
const SCHEDULE_DELAY: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);
/// How much later than the first request the retry asks the invocation to be due.
const RETRY_POSTPONEMENT: jiff::SignedDuration = jiff::SignedDuration::from_hours(1);

/// Card registry for the owner. Registered cards are live with their registered payload, other
/// cards are live as in [`TestCardService`], and revoked cards report `Revoked`.
#[derive(Default)]
pub(crate) struct PermissionCards {
    registered: Mutex<HashMap<CardId, StoredCard>>,
    revoked: Mutex<HashSet<CardId>>,
}

impl PermissionCards {
    pub(crate) fn register(&self, card: StoredCard) {
        self.registered.lock().unwrap().insert(card.card_id(), card);
    }

    pub(crate) fn revoke(&self, card_id: CardId) {
        self.revoked.lock().unwrap().insert(card_id);
    }
}

pub(crate) struct PermissionCardService {
    pub(crate) cards: Arc<PermissionCards>,
}

#[async_trait]
impl CardService for PermissionCardService {
    async fn record_revoked_cards(&self, card_ids: &[CardId]) {
        for card_id in card_ids {
            self.cards.revoke(*card_id);
        }
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        let mut states = TestCardService.check_cards(card_ids).await?;
        let registered = self.cards.registered.lock().unwrap();
        let revoked = self.cards.revoked.lock().unwrap();
        for (card_id, state) in states.iter_mut() {
            if revoked.contains(card_id) {
                *state = CardState::Revoked;
            } else if let Some(card) = registered.get(card_id) {
                *state = CardState::Live(Box::new(card.clone()));
            }
        }
        Ok(states)
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        TestCardService.create_runtime_card(card, provenance).await
    }
}

struct PermissionFixture {
    executor: TestWorkerExecutor,
    owner_component: ComponentDto,
    owner_id: OwnedAgentId,
    environment_id: EnvironmentId,
    account_id: AccountId,
    fingerprint: AgentFingerprint,
    probe: Tool,
    effects: Arc<Mutex<Vec<String>>>,
    cards: Arc<PermissionCards>,
    _effect_server: LocalHttpServer,
}

/// Starts an owner whose initial card keeps every default grant except the Tool class, and adds
/// `tool_grants`. Its `permission-probe` calls pass through the `runtime-bypass-permission`
/// middleware.
async fn permission_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    owner: &PrecompiledComponent,
    provider: &PrecompiledComponent,
    tool_grants: Vec<PolymorphicPermissionPattern>,
) -> anyhow::Result<PermissionFixture> {
    permission_fixture_with_overrides(
        last_unique_id,
        deps,
        owner,
        provider,
        tool_grants,
        TestExecutorOverrides::default(),
    )
    .await
}

async fn permission_fixture_with_overrides(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    owner: &PrecompiledComponent,
    provider: &PrecompiledComponent,
    tool_grants: Vec<PolymorphicPermissionPattern>,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<PermissionFixture> {
    let context = TestContext::new(last_unique_id);
    let publisher_environment_id = EnvironmentId::new();
    let environment = Arc::new(TestEnvironmentStateService::default());
    let cards = Arc::new(PermissionCards::default());
    let EffectServer {
        port: effect_port,
        server: effect_server,
        effects,
    } = start_effect_server().await?;
    environment.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["contextSecret".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("caller-secret".to_string())),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            create_card_service: Some(Arc::new({
                let cards = cards.clone();
                move || {
                    Arc::new(PermissionCardService {
                        cards: cards.clone(),
                    })
                }
            })),
            ..overrides
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&publisher_environment_id, provider)
        .store()
        .await?;
    let owner_component = executor
        .component_dep(&context.default_environment_id, owner)
        .update_agent_provision_config(OWNER_AGENT_TYPE, |config| {
            let positive = &mut config.initial_permissions.lower_bound.positive;
            positive.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Tool(_)));
            positive.extend(tool_grants);
        })
        .store()
        .await?;
    let MiddlewareChain {
        component: middleware_component,
        provider_metadata,
        middleware_metadata,
    } = store_middleware_chain(&executor, deps, &publisher_environment_id, provider).await?;
    let probe = provider_metadata
        .tools
        .iter()
        .find(|definition| definition.commands.nodes[0].name == PERMISSION_PROBE)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the provider does not define {PERMISSION_PROBE}"))?;
    let mut deployment = deployment_state(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    );
    install_chain(
        &mut deployment,
        &AgentTypeName(OWNER_AGENT_TYPE.to_string()),
        &ToolName::try_from(PERMISSION_PROBE).unwrap(),
        middleware_component.id,
        middleware_component.revision,
        &middleware_metadata.tool_middlewares,
        &[PERMISSION_MIDDLEWARE],
    );
    environment.set_tool_deployment(
        context.default_environment_id,
        owner_component.id,
        owner_component.revision,
        Some(deployment),
    );
    let owner_agent = agent_key!("ToolRuntimeBypassOwner", "permission-owner");
    let owner_id = executor
        .start_agent_with(
            &owner_component.id,
            owner_agent,
            HashMap::from([
                ("OWNER_MARKER".to_string(), "caller-config".to_string()),
                ("EFFECT_PORT".to_string(), effect_port.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&owner_id).await?.fingerprint;
    Ok(PermissionFixture {
        executor,
        owner_component,
        owner_id,
        environment_id: context.default_environment_id,
        account_id: context.account_id,
        fingerprint,
        probe,
        effects,
        cards,
        _effect_server: effect_server,
    })
}

fn probe_invocation(command: &str, path: &str) -> ToolResourcePattern {
    ToolResourcePattern::parse_with_definition(&format!("{command} {path:?}"), None)
        .expect("valid permission-probe invocation")
}

/// Grants `<command> "<path>"` on the caller component's `permission-probe`.
fn owner_grant(command: &str, path: &str) -> PolymorphicPermissionPattern {
    PolymorphicPermissionPattern::Tool(PolymorphicClassPermissionPattern {
        verb: Some(ToolVerb::Invoke),
        owner: PolymorphicToolOwnerPattern::ComponentTool {
            tool: PERMISSION_PROBE.to_string(),
        },
        recipient: RecipientPattern::Any,
        resource: probe_invocation(command, path),
    })
}

/// Grants `<command> "<path>"` on a `permission-probe` owned by the middleware component.
fn middleware_component_grant(command: &str, path: &str) -> PolymorphicPermissionPattern {
    PolymorphicPermissionPattern::Tool(PolymorphicClassPermissionPattern {
        verb: Some(ToolVerb::Invoke),
        owner: PolymorphicToolOwnerPattern::EnvTool {
            component: ComponentName(MIDDLEWARE_COMPONENT_NAME.to_string()),
            tool: PERMISSION_PROBE.to_string(),
        },
        recipient: RecipientPattern::Any,
        resource: probe_invocation(command, path),
    })
}

/// The scope-card form of [`owner_grant`]: scope cards carry concrete owners.
fn concrete_owner_grant(
    fixture: &PermissionFixture,
    command: &str,
    path: &str,
) -> PermissionPattern {
    PermissionPattern::Tool(ClassPermissionPattern {
        verb: Some(ToolVerb::Invoke),
        owner: ToolOwnerPattern::Tool {
            account: AccountEmail::new("test@golem"),
            application: ApplicationName::try_from("test-app".to_string()).unwrap(),
            environment: EnvironmentName::try_from("test-env").unwrap(),
            component: fixture.owner_component.component_name.clone(),
            tool: PERMISSION_PROBE.to_string(),
        },
        recipient: RecipientPattern::Any,
        resource: probe_invocation(command, path),
    })
}

fn tool_card(grants: Vec<PolymorphicPermissionPattern>) -> StoredCard {
    StoredCard::Polymorphic(PolymorphicCard {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: grants,
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
    })
}

/// Registers `card` with the card registry and queues its installation into the owner's wallet.
async fn install_card(fixture: &PermissionFixture, card: StoredCard) -> anyhow::Result<()> {
    fixture.cards.register(card.clone());
    fixture
        .executor
        .queue_card_install(&fixture.owner_id.agent_id, card)
        .await
}

/// Revokes `card_id` in the card registry and queues its revocation for the owner.
async fn revoke_card(fixture: &PermissionFixture, card_id: CardId) -> anyhow::Result<()> {
    fixture.cards.revoke(card_id);
    fixture
        .executor
        .queue_card_revocation(&fixture.owner_id.agent_id, card_id)
        .await
}

fn scope_card(
    root: CardId,
    lower_positive: Vec<PermissionPattern>,
    upper_negative: Vec<PermissionPattern>,
) -> ScopeCard {
    ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![root],
        lower_positive,
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative,
        expires_at: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// The outer call completed with this middleware result.
    Result(String),
    /// The outer call itself was denied.
    Denied,
    Other(String),
}

fn ok(result: &str) -> Outcome {
    Outcome::Result(format!("ok:{result}"))
}

fn inner_denied() -> Outcome {
    Outcome::Result("denied".to_string())
}

async fn probe(
    fixture: &PermissionFixture,
    key: &IdempotencyKey,
    command: &str,
    path: &str,
    scope: Option<ScopeCard>,
) -> anyhow::Result<Outcome> {
    let command_path = vec![command.to_string()];
    let index = fixture
        .probe
        .command_index_by_path(&command_path)
        .ok_or_else(|| anyhow::anyhow!("{PERMISSION_PROBE} has no {command} command"))?;
    let schema = fixture.probe.canonical_input_record_schema(index)?;
    let output = fixture
        .executor
        .invoke_external_tool_in_environment(
            fixture.environment_id,
            &fixture.owner_id.agent_id,
            fixture.fingerprint,
            key.clone(),
            ToolName::try_from(PERMISSION_PROBE).unwrap(),
            command_path,
            TypedSchemaValue::new(
                schema,
                SchemaValue::Record {
                    fields: vec![SchemaValue::String(path.to_string())],
                },
            ),
            InvocationContextStack::fresh(),
            callers::account(fixture.account_id),
            scope,
        )
        .await?;
    Ok(match output.result {
        AgentInvocationResult::ExternalTool { result: Ok(result) } => {
            match result.result.as_ref().map(|value| value.value()) {
                Some(SchemaValue::String(value)) => Outcome::Result(value.clone()),
                other => Outcome::Other(format!("unexpected result value: {other:?}")),
            }
        }
        AgentInvocationResult::ExternalTool {
            result: Err(SerializableToolRpcError::Denied(_)),
        } => Outcome::Denied,
        other => Outcome::Other(format!("{other:?}")),
    })
}

async fn probe_fresh(
    fixture: &PermissionFixture,
    command: &str,
    path: &str,
    scope: Option<ScopeCard>,
) -> anyhow::Result<Outcome> {
    probe(fixture, &IdempotencyKey::fresh(), command, path, scope).await
}

fn permission_effects(fixture: &PermissionFixture) -> Vec<String> {
    fixture
        .effects
        .lock()
        .unwrap()
        .iter()
        .filter(|effect| effect.starts_with("permission/"))
        .cloned()
        .collect()
}

async fn owner_oplog(
    fixture: &PermissionFixture,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    fixture
        .executor
        .get_oplog(&fixture.owner_id, OplogIndex::INITIAL)
        .await
}

fn entity_starts<'a>(
    oplog: &'a [PublicOplogEntryWithIndex],
    name: &'a str,
) -> impl Iterator<Item = OplogIndex> + 'a {
    oplog
        .iter()
        .filter_map(move |entry| match (&entry.entry, &entry.attribution) {
            (PublicOplogEntry::Start(start), PublicOplogEntryAttribution::Entity(entity))
                if start.function_name == ENTITY_INVOKE
                    && entity.invocation.entity.name == name =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
}

fn is_invocation_rejected(function_name: &str) -> bool {
    function_name.ends_with("invocation-rejected")
}

/// The durable records of tool calls rejected at admission.
fn rejection_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if is_invocation_rejected(&start.function_name) => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// Returns the entity invocation and invocation-rejected `Start`s that have no `End` or
/// `Cancelled`, and fails when one has more than one terminal.
fn unterminated_entity_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == ENTITY_INVOKE
                    || is_invocation_rejected(&start.function_name) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .filter(|start| {
            let terminals = oplog.call(*start).terminal_count();
            assert!(
                terminals <= 1,
                "entity invocation {start} has {terminals} terminals"
            );
            terminals == 0
        })
        .collect()
}

/// Fails when a positional record (`Start`, `End` or `Cancelled`) follows the last
/// `AgentInvocationFinished` before the next invocation starts.
fn assert_no_positional_records_after_last_finished(oplog: &[PublicOplogEntryWithIndex]) {
    let Some(finished) = oplog
        .iter()
        .rposition(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
    else {
        panic!("no invocation has finished");
    };
    for entry in oplog[finished + 1..]
        .iter()
        .take_while(|entry| !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    {
        assert!(
            !matches!(
                entry.entry,
                PublicOplogEntry::Start(_)
                    | PublicOplogEntry::End(_)
                    | PublicOplogEntry::Cancelled(_)
            ),
            "positional record {} follows AgentInvocationFinished at {}: {:?}",
            entry.oplog_index,
            oplog[finished].oplog_index,
            entry.entry
        );
    }
}

async fn wait_for_effect(fixture: &PermissionFixture, prefix: &str) -> anyhow::Result<String> {
    poll_until(
        SETTLE_TIMEOUT,
        EFFECT_POLL_INTERVAL,
        format!("a `{prefix}` effect"),
        || async {
            Ok(fixture
                .effects
                .lock()
                .unwrap()
                .iter()
                .find_map(|effect| effect.strip_prefix(prefix).map(str::to_string))
                .ok_or_else(|| format!("no `{prefix}` effect was recorded")))
        },
    )
    .await
}

/// An invocation key with the request it was recorded for and its recorded outcome.
struct RecordedCall {
    key: IdempotencyKey,
    command: &'static str,
    path: &'static str,
    scope: Option<ScopeCard>,
    outcome: Outcome,
}

/// Public oplog entry content without the rendering order of span attributes, which the public
/// oplog does not preserve across a reload.
fn comparable(entry: &PublicOplogEntryWithIndex) -> serde_json::Value {
    fn normalize(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Array(items) => {
                items.iter_mut().for_each(normalize);
                if items.iter().all(|item| {
                    item.as_object()
                        .is_some_and(|item| item.contains_key("key"))
                }) {
                    items.sort_by_key(|item| item.to_string());
                }
            }
            serde_json::Value::Object(fields) => fields.values_mut().for_each(normalize),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(entry).expect("public oplog entries serialize");
    normalize(&mut value);
    value
}

/// The leaf effects and owner oplog recorded before a simulated crash.
struct HistoryBeforeCrash {
    effects: Vec<String>,
    oplog: Vec<PublicOplogEntryWithIndex>,
}

/// Crashes the owner and recovers it from its oplog.
async fn crash_and_recover(fixture: &PermissionFixture) -> anyhow::Result<HistoryBeforeCrash> {
    let history = HistoryBeforeCrash {
        effects: permission_effects(fixture),
        oplog: owner_oplog(fixture).await?,
    };
    fixture.executor.simulated_crash(&fixture.owner_id).await?;
    fixture.executor.resume(&fixture.owner_id, true).await?;
    Ok(history)
}

impl HistoryBeforeCrash {
    /// Checks that replay neither repeated nor added a leaf effect or leaf invocation, and did
    /// not rewrite the history recorded before the crash.
    async fn assert_preserved(&self, fixture: &PermissionFixture) -> anyhow::Result<()> {
        assert_eq!(
            permission_effects(fixture),
            self.effects,
            "replaying recorded tool admissions repeated or added a leaf effect"
        );
        let oplog = owner_oplog(fixture).await?;
        if let Some((before, after)) = self
            .oplog
            .iter()
            .zip(oplog.iter())
            .find(|(before, after)| comparable(before) != comparable(after))
        {
            panic!("the restart rewrote recorded history:\nbefore: {before:#?}\nafter: {after:#?}");
        }
        assert!(
            oplog.len() >= self.oplog.len(),
            "the restart dropped recorded history"
        );
        assert_eq!(
            entity_starts(&oplog, PERMISSION_PROBE).count(),
            entity_starts(&self.oplog, PERMISSION_PROBE).count(),
            "the restart started a new leaf invocation for a recorded call"
        );
        assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
        Ok(())
    }
}

/// Crashes the owner, recovers it from its oplog, and checks that every invocation recorded
/// before the crash returns its recorded outcome without changing the recorded history.
async fn assert_recorded_outcomes_survive_restart(
    fixture: &PermissionFixture,
    recorded: &[RecordedCall],
) -> anyhow::Result<()> {
    let history = crash_and_recover(fixture).await?;
    for RecordedCall {
        key,
        command,
        path,
        scope,
        outcome,
    } in recorded
    {
        assert_eq!(
            &probe(fixture, key, command, path, scope.clone()).await?,
            outcome,
            "the recorded outcome of `{command} {path}` changed after the restart"
        );
    }
    history.assert_preserved(fixture).await
}

#[test]
#[timeout("3m")]
async fn underlying_admission_denies_middleware_rewritten_command_and_argument(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = permission_fixture(
        last_unique_id,
        deps,
        owner,
        provider,
        vec![
            owner_grant("read", "/public"),
            owner_grant("read", "/as-delete/public"),
            owner_grant("read", "/alias/secret"),
        ],
    )
    .await?;

    assert_eq!(
        probe_fresh(&fixture, "read", "/public", None).await?,
        ok("read:/public"),
        "a pass-through call whose inner representation is granted must be admitted"
    );
    assert_eq!(permission_effects(&fixture), vec!["permission/read/public"]);

    assert_eq!(
        probe_fresh(&fixture, "read", "/as-delete/public", None).await?,
        inner_denied(),
        "a granted outer command rewritten into a non-granted command must be denied"
    );
    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/secret", None).await?,
        inner_denied(),
        "a granted outer argument rewritten into a non-granted argument must be denied"
    );
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/public"],
        "a denied Underlying call reached the provider"
    );

    let oplog = owner_oplog(&fixture).await?;
    assert_eq!(
        entity_starts(&oplog, PERMISSION_MIDDLEWARE).count(),
        3,
        "every outer call must enter the middleware"
    );
    assert_eq!(
        entity_starts(&oplog, PERMISSION_PROBE).count(),
        1,
        "a denied Underlying call started the provider"
    );
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    Ok(())
}

#[test]
#[timeout("3m")]
async fn adapter_needs_caller_owned_grants_for_outer_and_inner_representations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = permission_fixture(
        last_unique_id,
        deps,
        owner,
        provider,
        vec![owner_grant("read", "/alias/public")],
    )
    .await?;

    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/public", None).await?,
        inner_denied(),
        "the outer grant alone must not admit the adapted inner call"
    );

    install_card(
        &fixture,
        tool_card(vec![middleware_component_grant("read", "/public")]),
    )
    .await?;
    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/public", None).await?,
        inner_denied(),
        "a grant naming the middleware component must not admit the inner call"
    );
    assert!(permission_effects(&fixture).is_empty());

    install_card(&fixture, tool_card(vec![owner_grant("read", "/public")])).await?;
    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/public", None).await?,
        ok("read:/public"),
        "grants for both the outer and the inner representation must admit the adapter"
    );
    assert_eq!(permission_effects(&fixture), vec!["permission/read/public"]);
    let oplog = owner_oplog(&fixture).await?;
    assert_eq!(entity_starts(&oplog, PERMISSION_PROBE).count(), 1);
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    Ok(())
}

#[test]
#[timeout("3m")]
async fn underlying_admission_composes_the_inherited_invocation_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = permission_fixture(last_unique_id, deps, owner, provider, Vec::new()).await?;

    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/public", None).await?,
        Outcome::Denied,
        "without a scope the owner holds no Tool grant"
    );
    let scope_lower = vec![
        concrete_owner_grant(&fixture, "read", "/alias/public"),
        concrete_owner_grant(&fixture, "read", "/public"),
    ];
    assert_eq!(
        probe_fresh(
            &fixture,
            "read",
            "/alias/public",
            Some(scope_card(CardId::new(), scope_lower, Vec::new())),
        )
        .await?,
        ok("read:/public"),
        "scope lower grants must authorize the Underlying call in the middleware Store"
    );
    assert_eq!(
        probe_fresh(
            &fixture,
            "read",
            "/alias/public",
            Some(scope_card(
                CardId::new(),
                vec![concrete_owner_grant(&fixture, "read", "/alias/public")],
                Vec::new(),
            )),
        )
        .await?,
        inner_denied(),
        "a scope that grants only the outer call must not admit the inner call"
    );
    assert_eq!(permission_effects(&fixture), vec!["permission/read/public"]);

    install_card(
        &fixture,
        tool_card(vec![
            owner_grant("read", "/as-delete/public"),
            owner_grant("delete", "/public"),
        ]),
    )
    .await?;
    assert_eq!(
        probe_fresh(&fixture, "read", "/as-delete/public", None).await?,
        ok("delete:/public"),
        "the wallet alone admits both representations"
    );
    assert_eq!(
        probe_fresh(
            &fixture,
            "read",
            "/as-delete/public",
            Some(scope_card(
                CardId::new(),
                Vec::new(),
                vec![concrete_owner_grant(&fixture, "delete", "/public")],
            )),
        )
        .await?,
        inner_denied(),
        "a scope upper restriction must deny the rewritten inner call that the wallet allows"
    );
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/public", "permission/delete/public"]
    );
    assert_eq!(
        unterminated_entity_starts(&owner_oplog(&fixture).await?),
        Vec::new()
    );
    Ok(())
}

/// Runs `/twice/public`: the middleware calls `read /public`, waits at a promise checkpoint
/// while the test revokes `revoked_card`, then calls `read /public` again.
async fn revocation_between_underlying_calls(
    fixture: Arc<PermissionFixture>,
    scope: Option<ScopeCard>,
    revoked_card: CardId,
) -> anyhow::Result<IdempotencyKey> {
    let key = IdempotencyKey::fresh();
    let call = tokio::spawn({
        let fixture = fixture.clone();
        let key = key.clone();
        async move { probe(&fixture, &key, "read", "/twice/public", scope).await }
    });
    let checkpoint = wait_for_effect(&fixture, "permission-ready/").await?;
    assert_eq!(permission_effects(&fixture), vec!["permission/read/public"]);

    revoke_card(&fixture, revoked_card).await?;
    fixture
        .executor
        .complete_promise(
            &fixture.owner_id.environment_id,
            &PromiseId {
                agent_id: fixture.owner_id.agent_id,
                fingerprint: fixture.fingerprint,
                oplog_idx: OplogIndex::from_u64(checkpoint.parse()?),
            },
            Vec::new(),
        )
        .await?;
    let outcome = within(HELD_CALL_TIMEOUT, "the revoked call settles", call).await???;
    assert_eq!(
        outcome,
        Outcome::Result("first=ok:read:/public;second=denied".to_string()),
        "the admission after the revocation must be denied"
    );
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/public"],
        "the denied admission reached the provider"
    );
    let oplog = owner_oplog(&fixture).await?;
    assert_eq!(entity_starts(&oplog, PERMISSION_PROBE).count(), 1);
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    Ok(key)
}

#[test]
#[timeout("3m")]
async fn scope_root_revoked_between_underlying_calls_denies_the_later_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        Arc::new(permission_fixture(last_unique_id, deps, owner, provider, Vec::new()).await?);
    let root = CardId::new();
    let scope = scope_card(
        root,
        vec![
            concrete_owner_grant(&fixture, "read", "/twice/public"),
            concrete_owner_grant(&fixture, "read", "/public"),
        ],
        Vec::new(),
    );
    let key =
        revocation_between_underlying_calls(fixture.clone(), Some(scope.clone()), root).await?;

    assert_recorded_outcomes_survive_restart(
        &fixture,
        &[RecordedCall {
            key,
            command: "read",
            path: "/twice/public",
            scope: Some(scope),
            outcome: Outcome::Result("first=ok:read:/public;second=denied".to_string()),
        }],
    )
    .await?;
    let fresh_scope = scope_card(
        CardId::new(),
        vec![concrete_owner_grant(&fixture, "read", "/public")],
        Vec::new(),
    );
    assert_eq!(
        probe_fresh(&fixture, "read", "/public", Some(fresh_scope)).await?,
        ok("read:/public"),
        "a fresh scope must authorize new work after the restart"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn wallet_card_revoked_between_underlying_calls_denies_the_later_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        Arc::new(permission_fixture(last_unique_id, deps, owner, provider, Vec::new()).await?);
    let card = tool_card(vec![
        owner_grant("read", "/twice/public"),
        owner_grant("read", "/public"),
    ]);
    let card_id = card.card_id();
    install_card(&fixture, card).await?;
    let key = revocation_between_underlying_calls(fixture.clone(), None, card_id).await?;

    assert_recorded_outcomes_survive_restart(
        &fixture,
        &[RecordedCall {
            key,
            command: "read",
            path: "/twice/public",
            scope: None,
            outcome: Outcome::Result("first=ok:read:/public;second=denied".to_string()),
        }],
    )
    .await?;
    assert_eq!(
        probe_fresh(&fixture, "read", "/public", None).await?,
        Outcome::Denied,
        "the revoked wallet card must not authorize new work"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn recorded_admission_and_denials_replay_unchanged_after_grants_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = permission_fixture(last_unique_id, deps, owner, provider, Vec::new()).await?;
    let first_card = tool_card(vec![
        owner_grant("read", "/public"),
        owner_grant("read", "/as-delete/public"),
    ]);
    let first_card_id = first_card.card_id();
    install_card(&fixture, first_card).await?;

    let admitted = IdempotencyKey::fresh();
    let inner_denial = IdempotencyKey::fresh();
    let outer_denial = IdempotencyKey::fresh();
    let recorded: [RecordedCall; 3] = [
        RecordedCall {
            key: admitted,
            command: "read",
            path: "/public",
            scope: None,
            outcome: ok("read:/public"),
        },
        RecordedCall {
            key: inner_denial,
            command: "read",
            path: "/as-delete/public",
            scope: None,
            outcome: inner_denied(),
        },
        RecordedCall {
            key: outer_denial,
            command: "delete",
            path: "/public",
            scope: None,
            outcome: Outcome::Denied,
        },
    ];
    for RecordedCall {
        key,
        command,
        path,
        scope,
        outcome,
    } in &recorded
    {
        assert_eq!(
            &probe(&fixture, key, command, path, scope.clone()).await?,
            outcome
        );
    }
    assert_eq!(permission_effects(&fixture), vec!["permission/read/public"]);

    // Under the changed grants each recorded call would get the opposite live decision.
    revoke_card(&fixture, first_card_id).await?;
    install_card(
        &fixture,
        tool_card(vec![
            owner_grant("read", "/as-delete/public"),
            owner_grant("delete", "/public"),
        ]),
    )
    .await?;

    assert_recorded_outcomes_survive_restart(&fixture, &recorded).await?;

    assert_eq!(
        probe_fresh(&fixture, "read", "/public", None).await?,
        Outcome::Denied,
        "new work must use the changed grants"
    );
    assert_eq!(
        probe_fresh(&fixture, "read", "/as-delete/public", None).await?,
        ok("delete:/public"),
        "new work must use the changed grants"
    );
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/public", "permission/delete/public"]
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn crash_during_an_admitted_call_repairs_it_and_denies_later_descendants(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        Arc::new(permission_fixture(last_unique_id, deps, owner, provider, Vec::new()).await?);
    let root = CardId::new();
    let scope = scope_card(
        root,
        vec![
            concrete_owner_grant(&fixture, "read", "/recover/public"),
            concrete_owner_grant(&fixture, "read", "/held/public"),
            concrete_owner_grant(&fixture, "read", "/public"),
        ],
        Vec::new(),
    );
    let key = IdempotencyKey::fresh();
    let call = tokio::spawn({
        let fixture = fixture.clone();
        let key = key.clone();
        let scope = scope.clone();
        async move { probe(&fixture, &key, "read", "/recover/public", Some(scope)).await }
    });
    // The leaf of the first Underlying call performs its effect and then waits at a promise.
    let checkpoint = wait_for_effect(&fixture, "held-ready/").await?;
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/held/public"]
    );
    let oplog = owner_oplog(&fixture).await?;
    let leaf = entity_starts(&oplog, PERMISSION_PROBE).collect::<Vec<_>>();
    assert_eq!(leaf.len(), 1, "the admitted leaf must have a durable Start");
    assert_eq!(oplog.call(leaf[0]).terminal_count(), 0);

    // Withdraw the inherited scope that admitted the leaf, then crash mid-execution.
    revoke_card(&fixture, root).await?;
    crash_and_recover(&fixture).await?;
    fixture
        .executor
        .complete_promise(
            &fixture.owner_id.environment_id,
            &PromiseId {
                agent_id: fixture.owner_id.agent_id,
                fingerprint: fixture.fingerprint,
                oplog_idx: OplogIndex::from_u64(checkpoint.parse()?),
            },
            Vec::new(),
        )
        .await?;
    let outcome = match within(HELD_CALL_TIMEOUT, "the interrupted call settles", call).await?? {
        Ok(outcome) => outcome,
        Err(error)
            if matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::Interrupted {
                    kind: InterruptKind::Restart
                })
            ) =>
        {
            probe(&fixture, &key, "read", "/recover/public", Some(scope)).await?
        }
        Err(error) => {
            return Err(error).context("the original recovery waiter failed unexpectedly");
        }
    };
    assert_eq!(
        outcome,
        Outcome::Result("first=ok:read:/held/public;second=denied".to_string()),
        "the recorded admission must complete and the new descendant must be denied"
    );
    assert_eq!(
        permission_effects(&fixture),
        vec!["permission/read/held/public"],
        "recovery repeated the leaf effect or admitted the new descendant"
    );
    let oplog = owner_oplog(&fixture).await?;
    assert_eq!(
        entity_starts(&oplog, PERMISSION_PROBE).collect::<Vec<_>>(),
        leaf,
        "recovery must complete the admitted leaf under its original Start"
    );
    assert_eq!(oplog.call(leaf[0]).terminal_count(), 1);
    assert_eq!(
        rejection_starts(&oplog).len(),
        1,
        "the descendant started after recovery must leave a durable rejection"
    );
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    assert_no_positional_records_after_last_finished(&oplog);
    Ok(())
}

/// One wake-invocation `insert` that the scheduler storage received.
#[derive(Debug, Clone)]
struct WakeInsert {
    id: ScheduleId,
    due: jiff::Timestamp,
    shard: ShardId,
    action: ScheduledAction,
}

/// Pauses the first invocation wake after the pending invocation commit, then loses that put.
/// Subsequent puts use the real storage so a retry must repair the missing registration.
#[derive(Debug)]
struct LostInvocationWake {
    inner: Arc<dyn SchedulerStorage + Send + Sync>,
    lose_next: AtomicBool,
    entered: Notify,
    release: Notify,
    attempts: Mutex<Vec<WakeInsert>>,
}

#[async_trait]
impl SchedulerStorage for LostInvocationWake {
    async fn reschedule(
        &self,
        id: &ScheduleId,
        owner: uuid::Uuid,
        due: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.reschedule(id, owner, due, now).await
    }

    async fn insert(
        &self,
        id: ScheduleId,
        due: jiff::Timestamp,
        shard: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let decoded = deserialize::<ScheduledAction>(action).unwrap();
        if matches!(decoded, ScheduledAction::WakeInvocation { .. }) {
            self.attempts.lock().unwrap().push(WakeInsert {
                id,
                due,
                shard,
                action: decoded,
            });
            if self.lose_next.swap(false, Ordering::AcqRel) {
                self.entered.notify_one();
                self.release.notified().await;
                return Ok(());
            }
        }
        self.inner.insert(id, due, shard, action).await
    }

    async fn cancel(&self, id: &ScheduleId) -> Result<(), SchedulerStorageError> {
        self.inner.cancel(id).await
    }

    async fn get_action(&self, id: &ScheduleId) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
        self.inner.get_action(id).await
    }

    async fn replace_action(
        &self,
        id: &ScheduleId,
        expected: &[u8],
        action: &[u8],
        due: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.replace_action(id, expected, action, due).await
    }

    async fn claim_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        self.inner.claim_due(now, assignment, limit, ttl).await
    }

    async fn count_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
    ) -> Result<u64, SchedulerStorageError> {
        self.inner.count_due(now, assignment).await
    }

    async fn extend_lease(
        &self,
        id: &ScheduleId,
        owner: Uuid,
        until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.extend_lease(id, owner, until, now).await
    }

    async fn ack(
        &self,
        id: &ScheduleId,
        owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.ack(id, owner, now).await
    }
}

#[test]
#[timeout("3m")]
async fn existing_owner_schedule_retry_repairs_lost_wake_with_original_pending_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let storage = Arc::new(Mutex::new(None));
    let fixture = Arc::new(
        permission_fixture_with_overrides(
            last_unique_id,
            deps,
            owner,
            provider,
            vec![
                owner_grant("read", "/public"),
                owner_grant("delete", "/other"),
            ],
            TestExecutorOverrides {
                wrap_scheduler_storage: Some(Arc::new({
                    let storage = storage.clone();
                    move |inner| {
                        let wrapped = Arc::new(LostInvocationWake {
                            inner,
                            lose_next: AtomicBool::new(true),
                            entered: Notify::new(),
                            release: Notify::new(),
                            attempts: Mutex::new(Vec::new()),
                        });
                        *storage.lock().unwrap() = Some(wrapped.clone());
                        wrapped
                    }
                })),
                ..Default::default()
            },
        )
        .await?,
    );
    let storage = storage.lock().unwrap().clone().unwrap();
    fixture
        .executor
        .interrupt_loaded_worker(
            &fixture.owner_id.agent_id,
            InterruptKind::Suspend(Timestamp::now_utc()),
        )
        .await?;
    let owned = OwnedAgentId::new(fixture.environment_id, &fixture.owner_id.agent_id);
    spin_until(
        SETTLE_TIMEOUT,
        "the target must unload before scheduling",
        || async {
            Ok(if fixture.executor.worker_is_loaded(&owned).await {
                Err("the target is still loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    assert_eq!(
        fixture
            .executor
            .get_worker_metadata(&fixture.owner_id)
            .await?
            .status,
        AgentStatus::Suspended
    );

    let key = IdempotencyKey::fresh();
    let request_key =
        InvocationRequestKey::external(fixture.executor.idempotency_scope(), Some(&key));
    let stored_key = fixture
        .executor
        .finalized_invocation_key(
            &fixture.owner_id.agent_id,
            &request_key,
            &format!("tool:{PERMISSION_PROBE}/read"),
        )
        .await?;
    let due = jiff::Timestamp::from_millisecond(jiff::Timestamp::now().as_millisecond()).unwrap()
        + SCHEDULE_DELAY;
    let request =
        |command: &str, path: &str, at: jiff::Timestamp| -> anyhow::Result<InvocationStart> {
            let command_path = vec![command.to_string()];
            let index = fixture.probe.command_index_by_path(&command_path).unwrap();
            let input = TypedSchemaValue::new(
                fixture.probe.canonical_input_record_schema(index)?,
                SchemaValue::Record {
                    fields: vec![SchemaValue::String(path.to_string())],
                },
            );
            Ok(InvocationStart {
                target: Some(id_target(&fixture.owner_id)),
                idempotency_key: Some(key.clone().into()),
                mode: AgentInvocationMode::Schedule as i32,
                schedule_at: Some(prost_types::Timestamp {
                    seconds: at.as_second(),
                    nanos: at.subsec_nanosecond() as u32 as i32,
                }),
                auth_ctx: Some(fixture.executor.auth_ctx().into()),
                caller: Some(callers::account(fixture.account_id).into()),
                environment_id: Some(fixture.environment_id.into()),
                component_owner_account_id: Some(fixture.account_id.into()),
                expected_callee_fingerprint: Some(fixture.fingerprint.0.into()),
                external_tool: Some(ExternalToolInvocation {
                    tool_name: PERMISSION_PROBE.to_string(),
                    command_path,
                    input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                    fresh_owner: false,
                    ..Default::default()
                }),
                request_key: Some(request_key.clone().into()),
                ..Default::default()
            })
        };
    let first_request = request("read", "/public", due)?;
    let retry_request = request("read", "/public", due + RETRY_POSTPONEMENT)?;
    let first = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.executor.invoke_agent_session(first_request).await }
    });
    storage.entered.notified().await;
    let before = owner_oplog(&fixture).await?;
    let pending = before.iter().filter_map(|entry| match &entry.entry {
        PublicOplogEntry::PendingAgentInvocation(params)
            if matches!(&params.invocation, PublicAgentInvocation::ExternalTool(tool) if tool.invocation_id == stored_key) => Some(params),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(
        pending.len(),
        1,
        "the pending invocation must commit before the wake put"
    );
    assert_eq!(
        pending[0].not_before.unwrap().to_millis(),
        due.as_millisecond() as u64
    );
    let PublicAgentInvocation::ExternalTool(original) = &pending[0].invocation else {
        unreachable!()
    };
    assert_eq!(original.command_path, vec!["read"]);
    assert_eq!(
        original.input.value(),
        &SchemaValue::Record {
            fields: vec![SchemaValue::String("/public".to_string())],
        }
    );
    let WakeInsert {
        id,
        due: original_due,
        shard,
        action: original_action,
    } = storage.attempts.lock().unwrap()[0].clone();
    let assignment = ShardAssignment::unexpiring(1, [shard]);
    storage.release.notify_one();
    first.await??;
    let missing = storage
        .inner
        .claim_due(due, &assignment, 100, WAKE_CLAIM_LEASE)
        .await?;
    assert!(
        missing.iter().all(|wake| wake.schedule_id != id),
        "the first wake registration was lost"
    );

    // Retries without a schedule time take the existing-result path; a changed request must
    // still be compared with the accepted one there, also without a deployment revision pin.
    let mut changed_input = request("read", "/other", due)?;
    changed_input.schedule_at = None;
    let mut changed_principal = request("read", "/public", due)?;
    changed_principal.schedule_at = None;
    changed_principal.caller = Some(callers::account(AccountId::new()).into());
    for (name, conflicting) in [
        ("changed input", changed_input),
        ("changed caller", changed_principal),
    ] {
        let conflict = fixture
            .executor
            .invoke_agent_session(conflicting)
            .await
            .expect_err(name);
        assert_eq!(
            conflict
                .invocation_error()
                .and_then(InvocationError::rejection_reason),
            Some(InvocationRejectionReason::IdempotencyConflict),
            "{name}: {conflict}"
        );
    }

    fixture.executor.invoke_agent_session(retry_request).await?;
    assert_eq!(
        storage.attempts.lock().unwrap().len(),
        2,
        "a pending Schedule retry must repair the wake registration"
    );
    let wakes = storage
        .inner
        .claim_due(due, &assignment, 100, WAKE_CLAIM_LEASE)
        .await?;
    let wakes = wakes
        .iter()
        .filter(|wake| wake.schedule_id == id)
        .collect::<Vec<_>>();
    assert_eq!(wakes.len(), 1, "the retry must persist exactly one wake");
    assert_eq!(wakes[0].due_at, original_due);
    assert_eq!(
        wakes[0].due_at, due,
        "the retry must not postpone the original deadline"
    );
    assert_eq!(
        wakes[0].action, original_action,
        "the retry must retain the original wake identity"
    );
    let ScheduledAction::WakeInvocation {
        target_worker_fingerprint,
        owned_agent_id,
        idempotency_key,
    } = &wakes[0].action
    else {
        panic!("the repaired wake must wake the original owner's pending invocation");
    };
    assert_eq!(*target_worker_fingerprint, fixture.fingerprint);
    assert_eq!(owned_agent_id.agent_id, fixture.owner_id.agent_id);
    assert_eq!(idempotency_key, &stored_key);
    assert_eq!(
        id,
        ScheduleId::for_invocation(fixture.fingerprint, &stored_key)
    );
    let after = owner_oplog(&fixture).await?;
    assert_eq!(
        after.iter().map(comparable).collect::<Vec<_>>(),
        before.iter().map(comparable).collect::<Vec<_>>(),
        "repair must not append or replace pending work"
    );
    assert_eq!(
        fixture
            .executor
            .get_worker_metadata(&fixture.owner_id)
            .await?
            .status,
        AgentStatus::Suspended
    );
    assert!(
        permission_effects(&fixture).is_empty(),
        "a future invocation must not execute during acceptance or retry"
    );
    Ok(())
}

/// Invokes a no-argument owner method under `scope` and returns its string result.
async fn invoke_owner_method_with_scope(
    fixture: &PermissionFixture,
    method: &str,
    scope: &ScopeCard,
) -> anyhow::Result<String> {
    let result = fixture
        .executor
        .invoke_agent_session({
            let mut start = fixture
                .executor
                .invocation(&fixture.owner_component, method)
                .on_agent(&fixture.owner_id)
                .with_component_id()
                .input(data_value!())?
                .build()?;
            start.scope_card = Some(scope.try_into().map_err(anyhow::Error::msg)?);
            start.request_key = Some(InvocationRequestKey::external(None, None).into());
            start
        })
        .await?;
    let Some(invocation_session_result::Result::MethodResult(value)) = result.result else {
        anyhow::bail!("unexpected owner method result: {:?}", result.result);
    };
    match SchemaValue::try_from(value).map_err(anyhow::Error::msg)? {
        SchemaValue::String(value) => Ok(value),
        other => anyhow::bail!("unexpected owner method value: {other:?}"),
    }
}

/// Tool and middleware code behaves as if it were inlined in the owner agent, so a scope
/// revocation consumed by a middleware Store must have the same effect on that Store's
/// Underlying calls as on the owner's later ambient calls: the revoked scope loses its ceiling.
#[test]
#[timeout("3m")]
async fn scope_revocation_consumed_by_middleware_gives_ambient_and_underlying_the_same_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = Arc::new(
        permission_fixture(
            last_unique_id,
            deps,
            owner,
            provider,
            vec![
                owner_grant("read", "/wait-delete/public"),
                owner_grant("read", "/public"),
                owner_grant("delete", "/public"),
            ],
        )
        .await?,
    );
    let root = CardId::new();
    let scope = scope_card(
        root,
        Vec::new(),
        vec![concrete_owner_grant(&fixture, "delete", "/public")],
    );
    let call = tokio::spawn({
        let fixture = fixture.clone();
        let scope = scope.clone();
        async move {
            invoke_owner_method_with_scope(&fixture, "underlying_then_ambient_delete", &scope).await
        }
    });
    // The middleware waits at a promise. The revocation is queued while every Store of the owner
    // is blocked, and the middleware Store consumes it before starting its delete.
    let checkpoint = wait_for_effect(&fixture, "wait-ready/").await?;
    revoke_card(&fixture, root).await?;
    fixture
        .executor
        .complete_promise(
            &fixture.owner_id.environment_id,
            &PromiseId {
                agent_id: fixture.owner_id.agent_id,
                fingerprint: fixture.fingerprint,
                oplog_idx: OplogIndex::from_u64(checkpoint.parse()?),
            },
            Vec::new(),
        )
        .await?;
    let result = within(HELD_CALL_TIMEOUT, "the owner invocation settles", call).await???;
    let (underlying, ambient) = result
        .strip_prefix("underlying=")
        .and_then(|rest| rest.split_once(";ambient="))
        .ok_or_else(|| anyhow::anyhow!("unexpected owner result: {result}"))?;
    assert_eq!(
        underlying, ambient,
        "the middleware Underlying delete and the owner's ambient delete must get the same outcome after the scope revocation"
    );
    assert_eq!(
        underlying, "ok:delete:/public",
        "revoking the root removes the scope ceiling"
    );
    let deletes = permission_effects(&fixture)
        .iter()
        .filter(|effect| *effect == "permission/delete/public")
        .count();
    assert_eq!(
        deletes, 2,
        "the provider effects must match the outcomes ({result})"
    );
    let oplog = owner_oplog(&fixture).await?;
    let middleware_start = entity_starts(&oplog, PERMISSION_MIDDLEWARE)
        .next()
        .expect("the outer call starts its middleware");
    let delete_start = entity_starts(&oplog, PERMISSION_PROBE)
        .next()
        .expect("the middleware starts the first delete");
    let delete = oplog
        .iter()
        .find(|entry| entry.oplog_index == delete_start)
        .expect("the first delete Start is recorded");
    let PublicOplogEntryAttribution::Entity(delete) = &delete.attribution else {
        panic!("the delete must have entity attribution");
    };
    assert_eq!(
        delete.ancestors.last().map(|parent| parent.start_index),
        Some(middleware_start),
        "the first delete must be a child of the gated middleware invocation"
    );
    let queued_at = oplog
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::CardEventQueued(params)
                if matches!(&params.event, PublicQueuedCardEvent::Revoke(event) if event.card_id == root))
        })
        .expect("the scope root revocation is queued");
    let revoked_at = oplog
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::CardRevokedCascade(params)
                if params.revoked_card_ids.contains(&root))
        })
        .expect("the queued scope root revocation is consumed");
    // A queued event retains its original attribution, not that of the consuming Store.
    // The primary awaits the outer result throughout this interval.
    assert!(
        middleware_start < queued_at && queued_at < revoked_at && revoked_at < delete_start,
        "the middleware must consume the scope root revocation before starting its delete"
    );
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    assert_no_positional_records_after_last_finished(&oplog);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn structural_wildcards_and_denials_apply_to_ambient_and_underlying_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_runtime_bypass_owner")] owner: &PrecompiledComponent,
    #[tagged_as("tool_runtime_bypass_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = permission_fixture(
        last_unique_id,
        deps,
        owner,
        provider,
        vec![
            owner_grant("read", "/public/*"),
            owner_grant("read", "/alias/public/**"),
        ],
    )
    .await?;
    let scope = scope_card(
        CardId::new(),
        Vec::new(),
        vec![concrete_owner_grant(&fixture, "read", "/public/secret*")],
    );
    let cases = [
        ("/public/visible", ok("read:/public/visible")),
        ("/alias/public/visible", ok("read:/public/visible")),
        ("/public/secret42", Outcome::Denied),
        ("/alias/public/secret42", inner_denied()),
        ("/public/nested/file", Outcome::Denied),
        ("/alias/public/nested/file", inner_denied()),
    ];
    for (path, expected) in cases {
        assert_eq!(
            probe_fresh(&fixture, "read", path, Some(scope.clone())).await?,
            expected,
            "{path}"
        );
    }
    assert_eq!(
        permission_effects(&fixture),
        vec![
            "permission/read/public/visible",
            "permission/read/public/visible"
        ]
    );
    install_card(&fixture, tool_card(vec![owner_grant("read", "/public/**")])).await?;
    for path in ["/public/nested/file", "/alias/public/nested/file"] {
        assert_eq!(
            probe_fresh(&fixture, "read", path, Some(scope.clone())).await?,
            ok("read:/public/nested/file")
        );
    }
    // The broader grant must not remove the scope's structural denial on either target.
    assert_eq!(
        probe_fresh(&fixture, "read", "/public/secret42", Some(scope.clone())).await?,
        Outcome::Denied
    );
    assert_eq!(
        probe_fresh(&fixture, "read", "/alias/public/secret42", Some(scope)).await?,
        inner_denied()
    );
    assert_eq!(
        permission_effects(&fixture),
        vec![
            "permission/read/public/visible",
            "permission/read/public/visible",
            "permission/read/public/nested/file",
            "permission/read/public/nested/file",
        ]
    );
    let oplog = owner_oplog(&fixture).await?;
    assert_eq!(unterminated_entity_starts(&oplog), Vec::new());
    assert_no_positional_records_after_last_finished(&oplog);
    Ok(())
}
