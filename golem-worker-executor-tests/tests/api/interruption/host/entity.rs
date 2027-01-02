//! Exercises the scoped-Store API below tool dispatch. The scope has no durable entity Start;
//! only real guest host calls are recorded. This proves active Store and meter registration,
//! not tool protocol recovery or entity-only numerical attribution of the exhausted capacity.
//! Raw host-call records are observed because public entity attribution needs a durable root.

use super::*;
use golem_common::base_model::json::NormalizedJsonValue;
use golem_common::model::InterruptKind;
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::ResolvedOwnerContext;
use golem_common::model::card::StoredCard;
use golem_common::model::component::ComponentName;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::{
    EntityActivation, EntityActivationPolicy, EntityInvocationId, EntityInvocationScope,
    ExecutableTarget, FilesystemCapability, InvocationExecutionMode, OwnedAgentEntityId,
};
use golem_common::model::oplog::OplogEntry;
use golem_common::model::tool::{
    CompiledToolBinding, SecretKeyScope, ToolBindingOwner, ToolFilesystemAccess, ToolName,
    ToolProvisionConfig, ToolSource,
};
use golem_common::model::{AgentInvocation, AgentInvocationResult};
use golem_test_framework::dsl::{GATE_TIMEOUT, poll_until, within};
use golem_worker_executor::durable_host::DurableWorkerCtxView;
use golem_worker_executor::services::active_agents::ActiveAgent;
use golem_worker_executor::services::oplog::{CommitLevel, TEST_READ};
use golem_worker_executor::services::{HasComponentService, HasOplog};
use golem_worker_executor::worker::Worker;
use golem_worker_executor::worker::entity_slot::EntitySlot;
use golem_worker_executor::worker::instance::InstanceHost;
use golem_worker_executor::worker::instance::OwnerRuntimeResources;
use golem_worker_executor::worker::invocation::{
    InvokeResult, invoke_observed_and_traced, lower_invocation,
};
use golem_worker_executor::workerctx::default::Context;
use golem_worker_executor::workerctx::{
    EntityInvocationManagement, InvocationManagement, WorkerCtx,
};
use golem_worker_executor_test_utils::TestCardService;
use golem_worker_executor_test_utils::callers;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use crate::api::interruption::support::{
    QuotaHarness, QuotaSetup, Resource, available_quota_policy, raw_history, wait_unloaded,
};

/// How often `pending_receive` reads the oplog again.
const RECEIVE_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[test]
#[timeout("60s")]
async fn memory_quota_stop_retires_active_scoped_entity_and_primary_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .policy(available_quota_policy())
        .configure(|config| config.agent_sockets.enabled = true)
        .overrides(TestExecutorOverrides {
            create_card_service: Some(Arc::new(|| Arc::new(TestCardService))),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let executor = &quota.executor;
    let context = &quota.context;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("Networking", "monthly-active-scoped-entity");
    let owned = OwnedAgentId::new(
        context.default_environment_id,
        &crate::agent::keyed_agent_id(component.environment_id, &name).agent_id,
    );
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let active = executor.production_active_agent(&owned).await.unwrap();
    let worker = active.primary();
    let authority_wallet = worker.get_wallet_cards().await?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&id.agent_id, &key, "tcp_collect_p3")
        .await?;
    let primary_listener = TcpListener::bind("127.0.0.1:0").await?;
    let entity_listener = TcpListener::bind("127.0.0.1:0").await?;
    executor
        .invoke_agent_with_key(
            &component,
            &name,
            &key,
            "tcp_collect_p3",
            data_value!(primary_listener.local_addr()?.port()),
        )
        .await?;
    let (primary_socket, _) = within(
        GATE_TIMEOUT,
        "primary TCP connection",
        primary_listener.accept(),
    )
    .await??;
    let primary_calls = pending_receive(&worker, OplogIndex::INITIAL, None).await?;
    let resources = active.resources();
    quota.limits.initialize_account(context.account_id).await?;
    let admitted_revision = quota.registry.current_limits().monthly_policy_revision;
    let mut scenario = ScopedEntityStop {
        quota,
        component,
        name,
        owned,
        id,
        active,
        worker,
        authority_wallet,
        resources,
        stored_key,
        primary_socket,
        primary_calls,
        entity_listener,
        admitted_revision,
    };
    // The host lives to the end of the test, as the instance host of a running entity does.
    let ScopedEntity {
        host: _host,
        active: entity,
    } = scenario.start_scoped_entity().await?;
    let entity_calls = entity.calls;
    let committed_prefix = scenario.stop_on_quota(entity).await?;
    scenario
        .check_stopped_oplog(&committed_prefix, entity_calls)
        .await?;
    scenario.check_settled_usage().await
}

/// The primary agent with its silent TCP receive open, under an available memory quota.
struct ScopedEntityStop {
    component: ComponentDto,
    name: ParsedAgentKey,
    owned: OwnedAgentId,
    id: OwnedAgentId,
    active: Arc<ActiveAgent<Context>>,
    worker: Arc<Worker<Context>>,
    authority_wallet: Vec<StoredCard>,
    resources: Arc<OwnerRuntimeResources>,
    stored_key: InvocationId,
    primary_socket: TcpStream,
    primary_calls: (OplogIndex, OplogIndex),
    entity_listener: TcpListener,
    admitted_revision: u64,
    /// Last, so that the executor drops after the workers and sockets.
    quota: QuotaHarness,
}

/// The scoped entity body whose guest TCP receive is open.
/// A started scoped entity and the instance host it runs on.
struct ScopedEntity {
    host: InstanceHost<Context>,
    active: ActiveEntity,
}

struct ActiveEntity {
    slot: Arc<EntitySlot>,
    entity: JoinHandle<Result<InvokeResult, WorkerExecutorError>>,
    socket: TcpStream,
    calls: (OplogIndex, OplogIndex),
    before_entity: OplogIndex,
    scope_index: OplogIndex,
}

impl ScopedEntityStop {
    /// Starts a scoped entity body on the primary's Store host and runs it until its guest
    /// TCP receive is open; the slot registers the live invocation with its memory.
    async fn start_scoped_entity(&self) -> anyhow::Result<ScopedEntity> {
        let component = &self.component;
        let name = &self.name;
        let worker = &self.worker;
        let active = &self.active;
        let entity_port = self.entity_listener.local_addr()?.port();
        let metadata = Arc::new(
            worker
                .component_service()
                .get_metadata(component.id, Some(component.revision))
                .await?,
        );
        let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
        let activation = Arc::new(
            EntityActivation::new(
                ExecutableTarget::new(component.id, component.revision),
                deployment_revision,
                EntityActivationPolicy::Tool {
                    implementation_name: ToolName::try_from("monthly-scoped-entity").unwrap(),
                    provision: ToolProvisionConfig::default(),
                    binding: Box::new(CompiledToolBinding {
                        deployment_revision,
                        release_id: None,
                        owner: ToolBindingOwner::AgentType {
                            agent_type_name: name.agent_type.clone(),
                        },
                        tool_name: ToolName::try_from("monthly-scoped-entity").unwrap(),
                        version: "1.0.0".to_string(),
                        metadata_version: "0.1.0".to_string(),
                        metadata_digest: Default::default(),
                        account_id: self.quota.context.account_id,
                        account_email: AccountEmail::new("test@golem"),
                        parameters: NormalizedJsonValue::new(serde_json::json!({})),
                        config_keys_readable: Default::default(),
                        secret_keys_readable: SecretKeyScope::All,
                        secret_keys_revealable: SecretKeyScope::All,
                        filesystem_access: ToolFilesystemAccess::Denied,
                        source: ToolSource::Component {
                            component_id: component.id,
                            component_revision: component.revision,
                            component_name: ComponentName("test:monthly-scoped-entity".to_string()),
                        },
                        shell: false,
                    }),
                    mcp_import: None,
                },
                FilesystemCapability::Incapable,
            )
            .unwrap(),
        );
        let slot = active.entity_slot(&activation.entity());
        let host = active.entity_instance_host(&activation, Some(metadata))?;
        assert!(Arc::ptr_eq(&host.owner_execution(), &active.execution()));
        assert!(Arc::ptr_eq(&host.owner_resources(), &self.resources));
        let before_entity = worker.oplog().current_oplog_index().await;
        let scope_index = before_entity.next();
        let caller = callers::agent(self.id.agent_id, name.agent_type.clone());
        // Like the instance-layer tests, install an in-memory scope without a tool dispatcher.
        // The index identifies the scope only; this test does not create a durable entity root.
        let scope = EntityInvocationScope::new(
            EntityInvocationId::new(
                OwnedAgentEntityId {
                    owner: self.owned.clone(),
                    entity: activation.entity(),
                },
                scope_index,
            )
            .unwrap(),
            before_entity,
            activation,
            caller.immediate.clone(),
            InvocationExecutionMode::Live,
            golem_common::model::InvocationId(uuid::Uuid::new_v4()),
            false,
            golem_common::model::InvocationId(uuid::Uuid::new_v4()),
        )
        .unwrap()
        .with_authority_wallet(self.authority_wallet.clone());
        let hosted = within(
            GATE_TIMEOUT,
            "entity Store instantiation",
            host.instantiate_entity_scoped(&scope, caller.clone()),
        )
        .await??;
        let expected_scope = scope.clone();
        let scoped_body = hosted.invoke_scoped(scope, caller.clone(), move |instance, store| {
            Box::pin(async move {
                assert_eq!(
                    store.data().entity_invocation_scope(),
                    Some(&expected_scope)
                );
                let parsed = store.data().parsed_agent_id().unwrap();
                let metadata = store.data().require_component_metadata()?.metadata.clone();
                let init_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
                store.data_mut().set_current_idempotency_key(init_key).await;
                store
                    .data_mut()
                    .set_current_invocation_context(InvocationContextStack::fresh())
                    .await?;
                let init = AgentInvocation::AgentInitialization {
                    ancestors: Default::default(),
                    idempotency_key: init_key,
                    input: parsed.parameters.value().clone(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller: caller.clone(),
                    parent_invocation: None,
                };
                // Entity execution bypasses primary pending admission. The entity scope remains Live.
                let result = invoke_observed_and_traced(
                    lower_invocation(
                        init,
                        &metadata,
                        &ResolvedOwnerContext::Agent(Box::new(parsed.clone())),
                        None,
                    )?,
                    store,
                    instance,
                    None,
                    None,
                )
                .await?;
                assert!(
                    matches!(&result, InvokeResult::Succeeded { result, .. }
                        if matches!(**result, AgentInvocationResult::AgentInitialization)),
                    "scoped entity initialization returned {result:?}"
                );
                drop(result);
                assert!(store.data().durable_ctx().total_linear_memory_size() > 0);
                let method_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
                store
                    .data_mut()
                    .set_current_idempotency_key(method_key)
                    .await;
                let method = AgentInvocation::AgentMethod {
                    ancestors: Default::default(),
                    idempotency_key: method_key,
                    method_name: "tcp_collect_p3".to_string(),
                    allow_streams: false,
                    input: data_value!(entity_port).value().clone().try_into().unwrap(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller,
                    parent_invocation: None,
                    scope_card: None,
                    authority: None,
                };
                invoke_observed_and_traced(
                    lower_invocation(
                        method,
                        &metadata,
                        &ResolvedOwnerContext::Agent(Box::new(parsed.clone())),
                        None,
                    )?,
                    store,
                    instance,
                    None,
                    None,
                )
                .await
            })
        });
        let mut entity = tokio::spawn(scoped_body);
        let entity_listener = &self.entity_listener;
        let (socket, _) = within(GATE_TIMEOUT, "scoped entity guest TCP connection", async {
            tokio::select! {
                accepted = entity_listener.accept() => accepted.map_err(anyhow::Error::from),
                result = &mut entity => Err(anyhow::anyhow!(
                    "scoped entity finished before TCP admission: {result:?}"
                )),
            }
        })
        .await??;
        let calls = pending_receive(worker, before_entity, Some(scope_index)).await?;
        let registered = slot.active_invocations();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].invocation_id.start_index(), scope_index);
        assert_eq!(registered[0].mode, InvocationExecutionMode::Live);
        assert!(registered[0].store_attached);
        assert!(registered[0].linear_memory_bytes > 0);
        assert!(!entity.is_finished());
        eprintln!(
            "[monthly-entity] primary calls={:?}, entity calls={calls:?}, registration={registered:?}",
            self.primary_calls
        );
        Ok(ScopedEntity {
            host,
            active: ActiveEntity {
                slot,
                entity,
                socket,
                calls,
                before_entity,
                scope_index,
            },
        })
    }

    /// Exhausts the memory quota. The accepted stop retires the scoped body and both sockets,
    /// keeps both receives open, holds the primary terminal append's receipt, and joins the
    /// physical cleanup. Returns the stored oplog before the stop.
    async fn stop_on_quota(&mut self, active: ActiveEntity) -> anyhow::Result<Vec<OplogEntry>> {
        let ActiveEntity {
            slot,
            entity,
            mut socket,
            calls,
            before_entity,
            scope_index,
        } = active;
        let quota = &self.quota;
        let executor = &quota.executor;
        let worker = &self.worker;
        let committed_prefix = executor.stored_oplog(&self.id.agent_id).await;
        let (selected, release_outcome) = executor
            .gate_next_invocation_outcome_append(&self.id.agent_id)
            .await;
        let mut raw = worker.raw_interrupt_for_test();
        quota
            .registry
            .set_policy(quota.exhausted_policy(&quota.policy));
        let refresh = tokio::spawn({
            let limits = quota.limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        let cause = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        assert!(matches!(cause, InterruptKind::Suspend(_)));
        assert_eq!(
            pending_receive(worker, OplogIndex::INITIAL, None).await?,
            self.primary_calls
        );
        assert_eq!(
            pending_receive(worker, before_entity, Some(scope_index)).await?,
            calls
        );
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        eprintln!("[monthly-entity] accepted {cause:?}, primary terminal append retains receipt");
        let entity_result =
            within(GATE_TIMEOUT, "scoped entity invocation retirement", entity).await??;
        eprintln!("[monthly-entity] scoped body outcome={entity_result:?}");
        // The guest's cooperative interrupt and the slot's cancellation race after owner fencing.
        match entity_result {
            Ok(InvokeResult::Interrupted { interrupt_kind, .. }) => {
                assert_eq!(interrupt_kind, cause)
            }
            Err(WorkerExecutorError::Runtime { details }) => {
                assert_eq!(details, "Entity body was cancelled")
            }
            other => panic!("scoped body must retire through the accepted stop: {other:?}"),
        }
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        let mut byte = [0_u8];
        assert_eq!(
            within(
                GATE_TIMEOUT,
                "entity socket physical close",
                socket.read(&mut byte)
            )
            .await??,
            0
        );
        within(GATE_TIMEOUT, "primary invocation outcome append", selected).await??;
        release_outcome.send(false).unwrap();
        assert_eq!(
            within(
                GATE_TIMEOUT,
                "primary socket physical close",
                self.primary_socket.read(&mut byte)
            )
            .await??,
            0
        );
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(worker, "joined physical unload").await?;
        within(
            GATE_TIMEOUT,
            "retained cleanup",
            worker.retained_cleanup_for_test(),
        )
        .await??;
        within(GATE_TIMEOUT, "usage batch", refresh).await??;
        within(GATE_TIMEOUT, "interrupt receipt", receipt.recv()).await??;
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed)
        ));
        assert_eq!(slot.active_invocation_count(), 0);
        assert_eq!(slot.charged_linear_memory_bytes(), 0);
        assert!(!slot.is_accepting());
        Ok(committed_prefix)
    }

    /// The stop keeps the stored prefix, records one Suspend and leaves both receives of the
    /// primary and of the entity body without a terminal.
    async fn check_stopped_oplog(
        &self,
        committed_prefix: &[OplogEntry],
        entity_calls: (OplogIndex, OplogIndex),
    ) -> anyhow::Result<()> {
        let stopped = raw_history(&self.worker).await?;
        let raw_after_stop = self.quota.executor.stored_oplog(&self.id.agent_id).await;
        assert!(raw_after_stop.len() >= committed_prefix.len());
        assert_eq!(&raw_after_stop[..committed_prefix.len()], committed_prefix);
        let stored_key = &self.stored_key;
        assert_eq!(stopped.count(|e| matches!(e, OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if idempotency_key == stored_key)), 1);
        assert_eq!(
            stopped.count(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. })),
            2
        );
        assert_eq!(
            stopped.count(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. })),
            1
        );
        assert_eq!(stopped.suspends(), 1);
        assert!(
            !stopped
                .entries
                .values()
                .any(|e| matches!(e, OplogEntry::Error { .. } | OplogEntry::Interrupted { .. }))
        );
        for interrupted_start in [
            self.primary_calls.0,
            self.primary_calls.1,
            entity_calls.0,
            entity_calls.1,
        ] {
            assert!(
                !stopped.entries.values().any(|e| matches!(e,
                    OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. }
                    if *start_index == interrupted_start
                )),
                "interrupted receive {interrupted_start} must remain incomplete"
            );
        }
        Ok(())
    }

    /// The closed window is charged at the admitted revision and stops accruing.
    async fn check_settled_usage(&self) -> anyhow::Result<()> {
        let quota = &self.quota;
        quota.limits.run_batch_for_test().await;
        let usage = quota.registry.applied_memory_byte_nanoseconds();
        assert!(usage > 0);
        assert!(
            quota
                .registry
                .applied_memory_byte_nanoseconds_at_revision(self.admitted_revision)
                > 0
        );
        quota.limits.run_batch_for_test().await;
        assert_eq!(quota.registry.applied_memory_byte_nanoseconds(), usage);
        eprintln!(
            "[monthly-entity] scoped body and both sockets retired, physical cleanup joined, one Suspend, no receive terminals, settled owner byte-nanoseconds={usage}"
        );
        Ok(())
    }
}

/// Polls `worker`'s committed oplog until it has one silent TCP `receive` after `after` with
/// the parent `parent`, and one `receive-chunk` under it, both without a terminal.
async fn pending_receive(
    worker: &Worker<Context>,
    after: OplogIndex,
    parent: Option<OplogIndex>,
) -> anyhow::Result<(OplogIndex, OplogIndex)> {
    poll_until(
        GATE_TIMEOUT,
        RECEIVE_POLL_INTERVAL,
        "committed silent TCP receive and chunk without terminal",
        move || async move {
            let oplog = worker.oplog();
            let observed_tip = oplog.current_oplog_index().await;
            oplog.commit(CommitLevel::Always).await?;
            let entries = oplog
                .read_exact(TEST_READ, OplogIndex::INITIAL, observed_tip.as_u64())
                .await?;
            let receives = entries.iter().filter_map(|(index, entry)| match entry {
                OplogEntry::Start { function_name, parent_start_index, .. }
                    if *index > after && function_name.to_string() == "sockets::types::tcp-socket::receive"
                        && *parent_start_index == parent => Some(*index),
                _ => None,
            }).collect::<Vec<_>>();
            if let [receive] = receives.as_slice() {
                let chunks = entries.iter().filter_map(|(index, entry)| match entry {
                    OplogEntry::Start { function_name, parent_start_index, .. }
                        if function_name.to_string() == "sockets::types::tcp-socket::receive-chunk"
                            && *parent_start_index == Some(*receive) => Some(*index),
                    _ => None,
                }).collect::<Vec<_>>();
                if let [chunk] = chunks.as_slice() {
                    for pending in [receive, chunk] {
                        assert!(!entries.values().any(|entry| matches!(entry,
                            OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. }
                                if start_index == pending
                        )));
                    }
                    return Ok(Ok((*receive, *chunk)));
                }
            }
            Ok(Err(format!("{} receive Starts", receives.len())))
        },
    )
    .await
}
