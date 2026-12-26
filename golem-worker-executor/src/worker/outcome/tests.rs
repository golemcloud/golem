use super::*;
use crate::durable_host::durable_stream::tests::TestOplog;
use crate::services::oplog::{Oplog, OplogReadError};
use crate::worker::interrupt::Interrupts;
use crate::worker::{InterruptEstablishment, PendingWorkerInterrupt, UnloadReason, UnloadRequest};
use futures::StreamExt;
use golem_common::model::Timestamp;
use golem_common::model::oplog::payload::OplogPayload;
use golem_service_base::error::worker_executor::OplogFailure;
use test_r::test;

struct ResultServices(Arc<TestOplog>);

impl HasOplog for ResultServices {
    fn oplog(&self) -> Arc<dyn Oplog> {
        self.0.clone()
    }
}

impl HasOplogService for ResultServices {
    fn oplog_service(&self) -> Arc<dyn crate::services::oplog::OplogService> {
        panic!("finished results need no service read")
    }
}

impl HasConfig for ResultServices {
    fn config(&self) -> Arc<GolemConfig> {
        panic!("finished results need no config")
    }
}

impl HasComponentService for ResultServices {
    fn component_service(&self) -> Arc<dyn crate::services::component::ComponentService> {
        panic!("finished results need no component lookup")
    }
}

async fn lazy_result(
    payload: OplogPayload<AgentInvocationResult>,
) -> (
    ResultServices,
    InvocationResult,
    OplogIndex,
    OwnedAgentId,
    AgentFingerprint,
) {
    let services = ResultServices(Arc::new(TestOplog::default()));
    services.0.add(OplogEntry::suspend()).await.unwrap();
    let index = services
        .0
        .add(OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::now_utc(),
            invocation_id: InvocationId(uuid::Uuid::new_v4()),
            result: golem_common::model::oplog::FinishedResult::Payload(payload),
            method_name: Some("count".into()),
            consumed_fuel: 17,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        })
        .await
        .unwrap();
    assert!(index > OplogIndex::INITIAL);
    let id = OwnedAgentId::new(
        golem_common::model::environment::EnvironmentId::new(),
        &golem_common::model::AgentId::from_parts(7, 42),
    );
    (
        services,
        InvocationResult::Lazy {
            oplog_idx: index,
            background_failure: None,
        },
        index,
        id,
        AgentFingerprint(uuid::Uuid::new_v4()),
    )
}

#[test]
async fn lazy_invocation_result_returns_unknown_payload_version() {
    let (services, mut result, index, id, fingerprint) =
        lazy_result(OplogPayload::SerializedInline {
            bytes: [vec![255], b"private payload".to_vec()].concat(),
            cached: None,
        })
        .await;
    let error = result
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap_err();
    assert_eq!(error.agent_id, id.agent_id);
    assert!(matches!(error.error, OplogReadError::Corruption { .. }));
    let message = error.to_string();
    assert!(
        message.contains(&format!("oplog index {index}")),
        "{message}"
    );
    assert!(message.contains("version: 255"), "{message}");
    assert!(!message.contains("private payload"), "{message}");
    assert!(matches!(
        WorkerExecutorError::from(error),
        WorkerExecutorError::OplogFailed { .. }
    ));
    assert!(matches!(
        result,
        InvocationResult::Lazy { oplog_idx, background_failure: None } if oplog_idx == index
    ));
}

#[test]
async fn lazy_invocation_result_returns_missing_payload_version() {
    let (services, mut result, index, id, fingerprint) =
        lazy_result(OplogPayload::SerializedInline {
            bytes: vec![],
            cached: None,
        })
        .await;
    let error = result
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap_err();
    assert_eq!(error.agent_id, id.agent_id);
    assert!(matches!(error.error, OplogReadError::Corruption { .. }));
    let message = error.to_string();
    assert!(
        message.contains(&format!("oplog index {index}")),
        "{message}"
    );
    assert!(
        message.contains("missing serialization version"),
        "{message}"
    );
    assert!(matches!(
        WorkerExecutorError::from(error),
        WorkerExecutorError::OplogFailed { .. }
    ));
    assert!(matches!(
        result,
        InvocationResult::Lazy { oplog_idx, background_failure: None } if oplog_idx == index
    ));
}

#[test]
async fn lazy_invocation_result_preserves_temporary_payload_failure() {
    let (services, mut result, index, id, fingerprint) = lazy_result(OplogPayload::External {
        payload_id: golem_common::model::oplog::PayloadId(uuid::Uuid::new_v4()),
        md5_hash: vec![],
        cached: None,
    })
    .await;
    let error = result
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap_err();
    assert_eq!(error.agent_id, id.agent_id);
    assert!(matches!(
        error.error,
        OplogReadError::SourceUnavailable { .. }
    ));
    assert!(error.is_transient());
    let message = error.to_string();
    assert!(
        message.contains(&format!("oplog index {index}")),
        "{message}"
    );
    assert!(matches!(
        WorkerExecutorError::from(error),
        WorkerExecutorError::RecoveryRequired { .. }
    ));
    assert!(matches!(
        result,
        InvocationResult::Lazy { oplog_idx, background_failure: None } if oplog_idx == index
    ));
}

#[test]
async fn lazy_invocation_result_hydrates_a_valid_payload_once() {
    let invocation = AgentInvocationResult::AgentMethod {
        output: golem_common::schema::SchemaValue::U32(42),
    };
    let (services, mut result, index, id, fingerprint) =
        lazy_result(OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(&invocation).unwrap(),
            cached: None,
        })
        .await;
    result
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap();
    let InvocationResult::Cached { result: Ok(output) } = &result else {
        panic!("expected cached result");
    };
    assert_eq!(output.result, invocation);
    assert_eq!(output.consumed_fuel, Some(17));
    assert_eq!(output.component_revision, Some(ComponentRevision::INITIAL));
    assert_eq!(output.oplog_index, Some(index));
    assert_eq!(output.agent_fingerprint, Some(fingerprint));
    let expected = output.clone();
    services.0.make_reads_unavailable([index]);
    result
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap();
    assert!(
        matches!(result, InvocationResult::Cached { result: Ok(output) } if output == expected)
    );
}

/// A persisted result index, or the background failure index of a result, that names a
/// readable entry of another kind is a permanently unreadable oplog of the agent at that index.
/// The result stays lazy, so nothing takes the read as an outcome.
#[test]
async fn a_result_index_at_an_entry_of_another_kind_is_unreadable_at_that_index() {
    let invocation = AgentInvocationResult::AgentMethod {
        output: golem_common::schema::SchemaValue::U32(42),
    };
    let (services, _, finished, id, fingerprint) = lazy_result(OplogPayload::SerializedInline {
        bytes: golem_common::serialization::serialize(&invocation).unwrap(),
        cached: None,
    })
    .await;
    let suspend = OplogIndex::from_u64(finished.as_u64() - 1);
    let cases = [
        (suspend, None, "invocation result index"),
        (finished, Some(suspend), "background failure index"),
    ];
    let outcomes = futures::future::join_all(cases.into_iter().map(
        |(oplog_idx, background_failure, source)| {
            let services = &services;
            let id = &id;
            async move {
                let mut result = InvocationResult::Lazy {
                    oplog_idx,
                    background_failure,
                };
                let error = result
                    .cache(id, AgentMode::Durable, fingerprint, services)
                    .await
                    .unwrap_err();
                (result, oplog_idx, background_failure, source, error)
            }
        },
    ))
    .await;
    assert!(
        outcomes
            .into_iter()
            .all(|(result, oplog_idx, background_failure, source, error)| {
                let message = error.to_string();
                error.agent_id == id.agent_id
                    && matches!(
                        &error.error,
                        OplogReadError::Corruption {
                            source: crate::services::oplog::OplogReadSource::Other(named),
                            ..
                        } if *named == source
                    )
                    && message.contains(&format!("oplog index {suspend}"))
                    && matches!(
                        WorkerExecutorError::from(error),
                        WorkerExecutorError::OplogFailed { .. }
                    )
                    && matches!(
                        result,
                        InvocationResult::Lazy { oplog_idx: idx, background_failure: failure }
                            if idx == oplog_idx && failure == background_failure
                    )
            })
    );
}

/// A result index at an `Exited` entry caches the exit as the result, and a background failure
/// index at an `Exited` entry is the exit of a finished result. Neither is a read error.
#[test]
async fn a_result_or_a_background_failure_at_an_exit_caches_the_exit() {
    let invocation = AgentInvocationResult::AgentMethod {
        output: golem_common::schema::SchemaValue::U32(42),
    };
    let (services, _, finished, id, fingerprint) = lazy_result(OplogPayload::SerializedInline {
        bytes: golem_common::serialization::serialize(&invocation).unwrap(),
        cached: None,
    })
    .await;
    let exited = services
        .0
        .add(OplogEntry::Exited {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();

    let mut exit = InvocationResult::Lazy {
        oplog_idx: exited,
        background_failure: None,
    };
    exit.cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap();
    assert!(
        matches!(
            &exit,
            InvocationResult::Cached {
                result: Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Exit,
                    ..
                })
            }
        ),
        "{exit:?}"
    );

    let mut background = InvocationResult::Lazy {
        oplog_idx: finished,
        background_failure: Some(exited),
    };
    background
        .cache(&id, AgentMode::Durable, fingerprint, &services)
        .await
        .unwrap();
    assert!(
        matches!(
            &background,
            InvocationResult::Cached { result: Ok(output) }
                if output.result == invocation
                    && output.background_failure == Some(BackgroundFailure::Exited)
        ),
        "{background:?}"
    );
}

#[test]
fn invocation_rejection_lookup_preserves_the_typed_error() {
    let key = InvocationId(uuid::Uuid::new_v4());
    let status = AgentStatusRecord::default();
    for (error, expected) in [
        (
            AgentError::InvalidRequest("method not found".to_string()),
            WorkerExecutorError::invalid_request("method not found"),
        ),
        (
            AgentError::PermissionDenied("not authorized".to_string()),
            WorkerExecutorError::permission_denied("not authorized"),
        ),
        (
            AgentError::ReentrantCall("calls its own caller".to_string()),
            WorkerExecutorError::ReentrantCall {
                details: "calls its own caller".to_string(),
            },
        ),
    ] {
        let actual = lookup_result_from_cached_result(
            &status,
            &key,
            InvocationResult::Cached {
                result: Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Error {
                        error,
                        retry_from: OplogIndex::INITIAL,
                        semantic_trap_retry_override: None,
                        provenance: crate::model::FailureProvenance::Host,
                    },
                    stderr: String::new(),
                }),
            },
        );
        assert!(matches!(actual, LookupResult::Complete(Err(error)) if error == expected));
    }
    assert!(matches!(
        lookup_result_from_cached_result(&status, &key, InvocationResult::Cancelled),
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    ));
}

fn initialization_position(
    terminal: u64,
    end: golem_common::model::InvocationEnd,
    operation: golem_common::model::InvocationOperation,
) -> golem_common::model::InvocationResultPosition {
    golem_common::model::InvocationResultPosition {
        terminal: OplogIndex::from_u64(terminal),
        request: Some(OplogIndex::from_u64(terminal - 1)),
        end,
        operation: Some(operation),
        accepted_at: Some(Timestamp::from(1_u64)),
        changed_at: Timestamp::from(2_u64),
    }
}

/// The status answers for a completed initialization whose terminal entry is below the retained
/// start, because a read of that entry is expired. A terminal entry at or after the start, a
/// result that did not complete and a result of another operation are read from the oplog.
#[test]
fn only_a_completed_initialization_below_the_start_is_answered_from_the_status() {
    use crate::services::oplog::retention::test_oplog::at;
    use golem_common::model::{InvocationEnd, InvocationOperation};

    let completed = initialization_position(
        5,
        InvocationEnd::Completed,
        InvocationOperation::Constructor,
    );
    assert!(initialization_finished_below_start(at(6), Some(&completed)));
    assert!(initialization_finished_below_start(at(9), Some(&completed)));
    assert!(!initialization_finished_below_start(
        at(5),
        Some(&completed)
    ));
    assert!(!initialization_finished_below_start(
        at(1),
        Some(&completed)
    ));
    assert!(!initialization_finished_below_start(at(6), None));
    [
        InvocationEnd::Failed,
        InvocationEnd::Retrying,
        InvocationEnd::Withdrawn,
        InvocationEnd::Cancelled,
    ]
    .into_iter()
    .for_each(|end| {
        let position = initialization_position(5, end, InvocationOperation::Constructor);
        assert!(
            !initialization_finished_below_start(at(6), Some(&position)),
            "{end:?}"
        );
    });
    let method = initialization_position(
        5,
        InvocationEnd::Completed,
        InvocationOperation::Method("increment".to_string()),
    );
    assert!(!initialization_finished_below_start(at(6), Some(&method)));
}

/// A fork whose initialization is below the retained start finds the key of the initialization
/// in the invocation results of its status. With the start at index 1 the walk reads every entry,
/// so the status gives no key.
#[test]
fn the_key_of_an_initialization_below_the_start_comes_from_the_status() {
    use crate::services::oplog::retention::test_oplog::at;
    use golem_common::model::{InvocationEnd, InvocationOperation};

    let initialization = InvocationId(uuid::Uuid::from_u128(0x1455));
    let method = InvocationId(uuid::Uuid::from_u128(0x1456));
    let mut status = AgentStatusRecord::default();
    status.invocation_results.insert(
        method,
        initialization_position(
            9,
            InvocationEnd::Completed,
            InvocationOperation::Method("increment".to_string()),
        ),
    );
    assert_eq!(initialization_key_below_start(at(4), &status), None);
    status.invocation_results.insert(
        initialization,
        initialization_position(
            3,
            InvocationEnd::Completed,
            InvocationOperation::Constructor,
        ),
    );
    assert_eq!(
        initialization_key_below_start(at(4), &status),
        Some(initialization)
    );
    assert_eq!(initialization_key_below_start(at(1), &status), None);
}

fn initialization_started(key: InvocationId) -> OplogEntry {
    match crate::services::oplog::retention::test_oplog::invocation_started() {
        OplogEntry::AgentInvocationStarted {
            timestamp,
            payload,
            trace_id,
            trace_states,
            invocation_context,
            wallet_pin,
            ..
        } => OplogEntry::AgentInvocationStarted {
            timestamp,
            ancestors: Default::default(),
            invocation_id: key,
            operation: Box::new(InvocationRequestOperation::AgentInitialization),
            payload,
            trace_id,
            trace_states,
            invocation_context,
            wallet_pin,
        },
        other => panic!("expected an invocation start, got {other:?}"),
    }
}

/// The walk for the initialization of a fork reads from the retained start. It finds an
/// initialization at or after the start, also after another invocation, and gives no key, with
/// no read error, for an initialization below the start.
#[test]
async fn the_initialization_walk_reads_from_the_retained_start() {
    use crate::services::oplog::retention::test_oplog::{
        RetainedOplog, dated_entry, invocation_started,
    };

    let key = InvocationId(uuid::Uuid::from_u128(0x1455));
    let after = RetainedOplog::new().await;
    after
        .add([
            after.create_entry(),
            dated_entry(2),
            invocation_started(),
            initialization_started(key),
            dated_entry(5),
        ])
        .await;
    after.advance(3).await;
    let status = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(5),
        ..AgentStatusRecord::default()
    };
    assert_eq!(
        find_initialization_key(after.open().await.as_ref(), &status)
            .await
            .unwrap(),
        Some(key)
    );

    let below = RetainedOplog::new().await;
    below
        .add([
            below.create_entry(),
            initialization_started(key),
            dated_entry(3),
            dated_entry(4),
            dated_entry(5),
        ])
        .await;
    below.advance(3).await;
    assert_eq!(
        find_initialization_key(below.open().await.as_ref(), &status)
            .await
            .unwrap(),
        None
    );
}

/// A method or constructor that ended because of a cancel request reads as cancelled; any other
/// recorded failure, including the one for a `cancelled` without a request, reads as failed.
#[test]
fn a_cancelled_result_reaches_its_waiters_as_cancelled() {
    let key = InvocationId(uuid::Uuid::new_v4());
    let status = AgentStatusRecord::default();
    let method = |error| InvocationResult::Cached {
        result: Err(FailedInvocationResult::Method {
            error,
            stderr: String::new(),
        }),
    };
    let constructor = |error| InvocationResult::Cached {
        result: Err(FailedInvocationResult::Trap {
            trap_type: TrapType::Error {
                error,
                retry_from: OplogIndex::INITIAL,
                semantic_trap_retry_override: None,
                provenance: crate::model::FailureProvenance::TargetReturned,
            },
            stderr: String::new(),
        }),
    };
    for result in [
        method(AgentError::Cancelled),
        constructor(AgentError::Cancelled),
    ] {
        assert!(matches!(
            lookup_result_from_cached_result(&status, &key, result),
            LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
        ));
    }
    let other = AgentError::InternalError("cancelled without a request".to_string());
    for result in [method(other.clone()), constructor(other.clone())] {
        assert!(matches!(
            lookup_result_from_cached_result(&status, &key, result),
            LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed { error, .. }))
                if error == other
        ));
    }
}

/// A cancelled constructor fails the agent, which stops the methods queued behind it: they fail,
/// and only the constructor reads cancelled. Other failures stop them with the same trap.
#[test]
fn a_cancelled_failure_fails_the_invocations_it_stops() {
    let key = InvocationId(uuid::Uuid::new_v4());
    let status = AgentStatusRecord::default();
    let trap = |error| TrapType::Error {
        error,
        retry_from: OplogIndex::INITIAL,
        semantic_trap_retry_override: None,
        provenance: crate::model::FailureProvenance::TargetReturned,
    };
    let lookup = |trap_type| {
        lookup_result_from_cached_result(
            &status,
            &key,
            InvocationResult::Cached {
                result: Err(FailedInvocationResult::Trap {
                    trap_type,
                    stderr: String::new(),
                }),
            },
        )
    };
    assert!(matches!(
        lookup(stopped_invocation_trap(&key, &trap(AgentError::Cancelled))),
        LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(_),
            ..
        }))
    ));
    let other = AgentError::PermanentError("boom".to_string());
    assert!(matches!(
        stopped_invocation_trap(&key, &trap(other.clone())),
        TrapType::Error { error, .. } if error == other
    ));
}

#[test]
async fn a_stop_after_the_ordinary_terminal_check_remains_for_the_invocation_loop() {
    let interrupts = Interrupts::default();
    assert!(interrupts.claim_pending_terminal().await.is_none());
    let kind = InterruptKind::Suspend(Timestamp::from(63_u64));
    {
        let mut guard = interrupts.lock().await;
        assert!(guard.queue(PendingWorkerInterrupt {
            kind,
            reacquire_permits: false,
            unload_request: UnloadRequest::ordinary(UnloadReason::Suspend),
            establishment: InterruptEstablishment::ready(),
        }));
    }
    assert_eq!(interrupts.take().await.unwrap().kind, kind);
    assert!(interrupts.take().await.is_none());
}

#[test]
fn monthly_mapping_requires_exact_accepted_kind_and_ephemeral_mode() {
    let config = GolemConfig::default();
    let kind = InterruptKind::Suspend(Timestamp::from(50_u64));
    let other = InterruptKind::Suspend(Timestamp::from(51_u64));
    for exhaustion in [
        MonthlyResourceExhaustion::Compute,
        MonthlyResourceExhaustion::Memory,
        MonthlyResourceExhaustion::DurableStorage,
        MonthlyResourceExhaustion::EphemeralStorage,
    ] {
        let accepted = Some((kind, exhaustion));
        assert!(monthly_interrupt_error(kind, AgentMode::Durable, &accepted, &config).is_none());
        assert!(monthly_interrupt_error(other, AgentMode::Ephemeral, &accepted, &config).is_none());
        let actual =
            monthly_interrupt_error(kind, AgentMode::Ephemeral, &accepted, &config).unwrap();
        let expected = crate::worker::invocation_loop::monthly_resource_exhausted_invocation_error(
            &config, exhaustion,
        );
        assert_eq!(actual, expected);
        let trap = monthly_failure::<crate::workerctx::default::Context>(
            &TrapType::Interrupt(kind),
            AgentMode::Ephemeral,
            &accepted,
            &config,
            false,
            OplogIndex::from_u64(37),
        )
        .expect("monthly exhaustion converts the accepted suspension");
        assert!(
            crate::durable_host::ephemeral_suspend_trap(
                AgentMode::Ephemeral,
                &trap,
                OplogIndex::from_u64(37)
            )
            .is_none(),
            "the active-suspend fallback must not replace the monthly error"
        );
        assert_eq!(trap.as_golem_error(""), Some(expected));
    }
}

#[test]
fn monthly_policy_outage_preserves_its_reason_in_ephemeral_suspend_failure() {
    let config = GolemConfig::default();
    let retry_from = OplogIndex::from_u64(37);
    let suspend = TrapType::Interrupt(InterruptKind::Suspend(Timestamp::from(50_u64)));
    let converted = monthly_failure::<crate::workerctx::default::Context>(
        &suspend,
        AgentMode::Ephemeral,
        &None,
        &config,
        true,
        retry_from,
    )
    .expect("an active ephemeral policy outage is terminal");
    assert!(matches!(&converted,
        TrapType::Error {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError { reason }),
            retry_from: anchor,
            semantic_trap_retry_override: None, .. } if reason.contains("Monthly enforcement unavailable") && *anchor == retry_from));
    assert!(
        crate::durable_host::ephemeral_suspend_trap(AgentMode::Ephemeral, &converted, retry_from)
            .is_none(),
        "the generic suspension conversion must preserve the monthly reason"
    );
    for (mode, trap, unavailable) in [
        (AgentMode::Durable, suspend.clone(), true),
        (AgentMode::Ephemeral, suspend, false),
        (
            AgentMode::Ephemeral,
            TrapType::Interrupt(InterruptKind::Interrupt(Timestamp::from(51_u64))),
            true,
        ),
        (
            AgentMode::Ephemeral,
            TrapType::Interrupt(InterruptKind::ShardLost),
            true,
        ),
        (AgentMode::Ephemeral, TrapType::Exit, true),
    ] {
        assert!(
            monthly_failure::<crate::workerctx::default::Context>(
                &trap,
                mode,
                &None,
                &config,
                unavailable,
                retry_from,
            )
            .is_none()
        );
    }
}

struct WrappedOplogBootstrap(
    Arc<dyn crate::services::oplog::OplogService>,
    crate::storage::keyvalue::fault_injecting::KeyValueStorageFaults,
    Arc<std::sync::OnceLock<golem_service_base::model::component::Component>>,
);

/// A component service that knows the metadata of the resident worker's component, as the
/// registry would, and asks the configured service for everything else.
struct ResidentComponentService {
    inner: Arc<dyn crate::services::component::ComponentService>,
    component: Arc<std::sync::OnceLock<golem_service_base::model::component::Component>>,
}

#[async_trait::async_trait]
impl crate::services::component::ComponentService for ResidentComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: golem_common::model::component::ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<
        (
            wasmtime::component::Component,
            golem_service_base::model::component::Component,
        ),
        WorkerExecutorError,
    > {
        self.inner
            .get(engine, component_id, component_revision)
            .await
    }

    async fn get_metadata(
        &self,
        component_id: golem_common::model::component::ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        match self.component.get() {
            Some(component) if component.id == component_id => Ok(component.clone()),
            _ => self.inner.get_metadata(component_id, forced_revision).await,
        }
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: golem_common::model::environment::EnvironmentId,
        resolving_application: golem_common::model::application::ApplicationId,
        resolving_account: golem_common::model::account::AccountId,
    ) -> Result<Option<golem_common::model::component::ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<golem_service_base::model::component::Component> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_all_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await
    }
}

#[async_trait::async_trait]
impl crate::Bootstrap<crate::workerctx::default::Context> for WrappedOplogBootstrap {
    fn wrap_key_value_storage(
        &self,
        storage: Arc<dyn crate::storage::keyvalue::KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn crate::storage::keyvalue::KeyValueStorage + Send + Sync> {
        Arc::new(
            crate::storage::keyvalue::fault_injecting::FaultInjectingKeyValueStorage::new(
                storage,
                self.1.clone(),
            ),
        )
    }

    fn create_additional_deps(
        &self,
        _: Arc<dyn golem_service_base::clients::registry::RegistryService>,
    ) -> crate::services::NoAdditionalDeps {
        crate::services::NoAdditionalDeps
    }

    fn wrap_oplog_service(
        &self,
        _: Arc<dyn crate::services::oplog::OplogService>,
    ) -> Arc<dyn crate::services::oplog::OplogService> {
        self.0.clone()
    }

    fn create_component_service(
        &self,
        golem_config: &GolemConfig,
        registry_service: Arc<dyn golem_service_base::clients::registry::RegistryService>,
        blob_storage: Arc<dyn golem_service_base::storage::blob::BlobStorage>,
    ) -> Arc<dyn crate::services::component::ComponentService> {
        Arc::new(ResidentComponentService {
            inner: crate::services::component::configured(
                &golem_config.component_cache,
                &golem_config.compiled_component_service,
                registry_service,
                blob_storage,
            ),
            component: self.2.clone(),
        })
    }
}

/// A resident worker over a primary oplog whose indexed reads a test can fail, and over a
/// key-value storage whose labelled operations a test can fail and count, with the production
/// status actor and result lookup.
struct ResidentWorker {
    worker: Arc<Worker<crate::workerctx::default::Context>>,
    oplog: Arc<dyn Oplog>,
    indexed: Arc<crate::services::oplog::tests::ReadCountingIndexedStorage>,
    kv_faults: crate::storage::keyvalue::fault_injecting::KeyValueStorageFaults,
    activator: Arc<
        crate::services::worker_activator::LazyWorkerActivator<crate::workerctx::default::Context>,
    >,
    shutdown: crate::services::shutdown::Shutdown,
    _tasks: tokio::task::JoinSet<anyhow::Result<()>>,
}

impl ResidentWorker {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// A resident worker of an executor whose configuration `configure` changes.
    async fn start_with(configure: impl FnOnce(&mut GolemConfig)) -> Self {
        Self::start_owner(configure, None, 0).await
    }

    /// A resident worker whose oplog buffers its entries until a commit, as the production oplog
    /// does, and whose account meters compute, so a monthly policy applies to it.
    async fn start_buffered() -> Self {
        Self::start_owner(
            |config| config.resource_usage_metering.compute = true,
            None,
            1024,
        )
        .await
    }

    /// A resident standalone tool owner of the invocation `key`.
    async fn start_standalone(key: InvocationId) -> Self {
        Self::start_owner(|_| {}, Some(key), 0).await
    }

    /// A resident worker whose oplog commits by itself after `max_operations_before_commit`
    /// buffered entries; with 0, each entry is written when it is added.
    async fn start_owner(
        configure: impl FnOnce(&mut GolemConfig),
        standalone: Option<InvocationId>,
        max_operations_before_commit: u64,
    ) -> Self {
        use crate::services::HasShardService;
        use crate::services::golem_config::*;
        use crate::services::oplog::tests::{
            ReadCountingIndexedStorage, create_test_entry, default_execution_status,
            default_last_known_status, make_agent_metadata,
        };
        use crate::services::oplog::{OplogService, PrimaryOplogService};
        use crate::worker::status::calculate_last_known_status_for_existing_worker;
        use crate::worker::{GetOrCreateWorkerResult, ResolvedOwnerContext};
        use futures::FutureExt;
        use golem_common::model::account::{AccountEmail, AccountId};
        use golem_common::model::agent::{AgentMode, AgentTypeName, ParsedAgentKey, Snapshotting};
        use golem_common::model::application::{ApplicationId, ApplicationName};
        use golem_common::model::component::ComponentName;
        use golem_common::model::component_metadata::ComponentMetadata;
        use golem_common::model::diff::Hash;
        use golem_common::model::environment::{EnvironmentId, EnvironmentName};
        use golem_common::model::{AgentId, RetryConfig};
        use golem_common::schema::agent::{
            AgentConstructorSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
        };
        use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
        use golem_service_base::config::{BlobStorageConfig, InMemoryBlobStorageConfig};
        use golem_service_base::model::component::Component;
        use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
        use std::collections::{BTreeMap, HashMap};
        use std::time::Duration;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let kv_faults = crate::storage::keyvalue::fault_injecting::KeyValueStorageFaults::default();
        let service = Arc::new(
            PrimaryOplogService::new(
                indexed.clone(),
                Arc::new(InMemoryBlobStorage::new()),
                max_operations_before_commit,
                0,
                1024,
                0,
                RetryConfig {
                    max_attempts: 2,
                    min_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    ..Default::default()
                },
            )
            .await,
        );
        let mut config = GolemConfig {
            key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
            indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
            scheduler_storage: SchedulerStorageConfig::InMemory(SchedulerStorageInMemoryConfig {}),
            blob_storage: BlobStorageConfig::InMemory(InMemoryBlobStorageConfig {}),
            resource_limits: ResourceLimitsConfig::Disabled(ResourceLimitsDisabledConfig {}),
            ..Default::default()
        };
        config.filesystem_storage.mode = FilesystemStorageMode::Temporary;
        config.engine.enable_fs_cache = false;
        config.oplog.sweep.enabled = false;
        config.agent_status_flush.enabled = false;
        config.agent_status_checkpoint.enabled = false;
        configure(&mut config);
        config.set_golem_issuer(crate::test_callers::TEST_ISSUER.parse().unwrap());
        let shutdown = crate::services::shutdown::Shutdown::new();
        let mut tasks = tokio::task::JoinSet::new();
        let activator = Arc::new(crate::services::worker_activator::LazyWorkerActivator::new());
        let resident_component = Arc::new(std::sync::OnceLock::new());
        let (deps, _epoch, _) =
            crate::create_worker_executor_impl::<crate::workerctx::default::Context, _>(
                config,
                &WrappedOplogBootstrap(
                    service.clone(),
                    kv_faults.clone(),
                    resident_component.clone(),
                ),
                tokio::runtime::Handle::current(),
                &activator,
                shutdown.clone(),
                &mut tasks,
                golem_service_base::storage::blob::s3::ConfiguredS3BlobStorageFactory::default(),
            )
            .await
            .unwrap();
        deps.shard_service().install_unexpiring(
            1,
            &HashMap::from([(
                golem_common::model::ShardId::new(0),
                golem_common::model::ShardEpoch(0),
            )]),
        );

        let environment_id = EnvironmentId::new();
        let id = OwnedAgentId::new(
            environment_id,
            &match standalone {
                Some(invocation_id) => AgentId::standalone_tool_invocation(
                    environment_id,
                    7u32.try_into().unwrap(),
                    invocation_id,
                ),
                None => AgentId::from_parts(7, 1628),
            },
        );
        let account = AccountId::new();
        let parsed = ParsedAgentKey::new(
            AgentTypeName("Counter".into()),
            TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(Vec::new())),
                SchemaValue::Record { fields: Vec::new() },
            ),
        );
        let mut metadata = make_agent_metadata(id.agent_id, account, id.environment_id);
        metadata.agent_type_name = Some(parsed.agent_type.clone());
        metadata.constructor_parameters = Some(parsed.canonical_parameters().unwrap());
        let mut create = create_test_entry(
            id.agent_id,
            AgentMode::Durable,
            ComponentRevision::INITIAL,
            id.environment_id,
            account,
            metadata.fingerprint.0,
        );
        let OplogEntry::Create { parameters, .. } = &mut create else {
            unreachable!()
        };
        parameters.agent_type_name = metadata.agent_type_name.clone();
        parameters.constructor_parameters = metadata.constructor_parameters.clone();
        if let Some(invocation_id) = standalone {
            let tool = Box::new(golem_common::model::oplog::StandaloneToolInvocation {
                consumer: golem_common::model::environment::EnvironmentIdentity {
                    account_id: account,
                    ..crate::test_tools::consumer_identity(metadata.environment_id)
                },
                tool_name: "standalone-owner".to_string().try_into().unwrap(),
                command_path: vec![],
                invocation_id,
                caller: Caller::anonymous(),
                activation: crate::test_tools::tool_activation(
                    "standalone-owner".to_string().try_into().unwrap(),
                    golem_common::model::tool::ToolSource::Component {
                        component_id: metadata.component_id.unwrap(),
                        component_revision: ComponentRevision::INITIAL,
                        component_name: "test:tool".try_into().unwrap(),
                    },
                    golem_common::model::tool::ToolBindingOwner::Declaration,
                    Default::default(),
                ),
            });
            parameters.owner_kind = golem_common::model::agent::OwnerKind::StandaloneTool;
            parameters.component_id = metadata.component_id;
            parameters.standalone_tool = Some(tool.clone());
            metadata.owner_kind = golem_common::model::agent::OwnerKind::StandaloneTool;
            metadata.standalone_tool = Some(tool);
        }
        let oplog = service
            .create_fresh(
                &mut service.lock_lifecycle(&id.agent_id).await,
                &id,
                AgentMode::Durable,
                create,
                metadata.clone(),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        let status =
            calculate_last_known_status_for_existing_worker(&deps, &id, AgentMode::Durable, None)
                .await
                .unwrap();
        let component = Component {
            id: metadata.component_id.unwrap(),
            revision: ComponentRevision::INITIAL,
            environment_id: id.environment_id,
            component_name: ComponentName("counter".into()),
            hash: Hash::empty(),
            application_id: ApplicationId::new(),
            account_id: account,
            account_email: AccountEmail::new("owner@example.com"),
            application_name: ApplicationName("test".into()),
            environment_name: EnvironmentName::try_from("test").unwrap(),
            component_size: 0,
            metadata: ComponentMetadata::from_parts(
                Default::default(),
                Vec::new(),
                vec![AgentTypeSchema {
                    type_name: parsed.agent_type.clone(),
                    kind: AgentTypeKind::Regular,
                    description: String::new(),
                    source_language: String::new(),
                    schema: SchemaGraph::empty(),
                    constructor: AgentConstructorSchema {
                        name: None,
                        description: String::new(),
                        prompt_hint: None,
                        input_schema: InputSchema::parameters([]),
                    },
                    methods: Vec::new(),
                    dependencies: Vec::new(),
                    mode: AgentMode::Durable,
                    serial: true,
                    http_mount: None,
                    snapshotting: Snapshotting::Disabled(golem_schema::Empty {}),
                    config: Vec::new(),
                    a2a: None,
                }],
                BTreeMap::from([(
                    parsed.agent_type.clone(),
                    golem_common::base_model::component_metadata::AgentTypeProvisionConfig {
                        initial_permissions:
                            golem_common::model::component::AgentTypeInitialPermissions::default_for_recipient(
                                golem_common::model::card::recipient::RecipientPattern::Account {
                                    account: AccountEmail::new("owner@example.com"),
                                },
                            )
                            .to_polymorphic_card(),
                        plugins: Default::default(),
                        env: BTreeMap::new(),
                        config: Vec::new(),
                        files: Vec::new(),
                    },
                )]),
            ),
            created_at: jiff::Timestamp::now(),
            wasm_hash: Hash::empty(),
            package_metadata: None,
            object_store_key: String::new(),
        };
        resident_component.set(component.clone()).unwrap();
        metadata.last_known_status = status.clone();
        let initial = GetOrCreateWorkerResult {
            initial_worker_metadata: metadata,
            current_status: Arc::new(arc_swap::ArcSwap::from_pointee(status)),
            persisted_status: None,
            execution_status: Arc::new(std::sync::RwLock::new(
                crate::model::ExecutionStatus::Suspended {
                    agent_mode: AgentMode::Durable,
                    timestamp: Timestamp::now_utc(),
                },
            )),
            owner_context: ResolvedOwnerContext::Agent(Box::new(parsed)),
            snapshot_policy: SnapshotPolicy::Disabled,
            oplog: oplog.clone(),
            initial_component: Some(Arc::new(component)),
            reconstructed_ephemeral: false,
            newly_created: false,
        };
        let worker = Worker::<crate::workerctx::default::Context>::unresolved(
            &deps,
            Arc::new(crate::services::card_interest::CardInterestIndex::new()),
            id,
        );
        let constructing = worker.clone();
        let (_, initialized) = worker
            .initialize_with(
                async move {
                    constructing
                        .finish_construction(std::time::Instant::now(), Ok(initial))
                        .await
                }
                .boxed(),
            )
            .await;
        initialized.unwrap();
        Self {
            worker,
            oplog,
            indexed,
            kv_faults,
            activator,
            shutdown,
            _tasks: tasks,
        }
    }

    /// Installs a running generation whose commands the test receives, without an instance.
    async fn install_running(&self) -> tokio::sync::mpsc::UnboundedReceiver<WorkerCommand> {
        use crate::worker::lifecycle::state::LifecycleTransition;
        use crate::worker::{RunningWorker, WaitingWorker};
        let (sender, commands) = tokio::sync::mpsc::unbounded_channel();
        let start_attempt = uuid::Uuid::new_v4();
        let mut lifecycle = self.worker.instance.lock().await;
        let LifecycleTransition::Unloaded(unloaded) = lifecycle.transition() else {
            panic!("a resident worker starts unloaded");
        };
        unloaded.wait_for_permit(WaitingWorker {
            handle: tokio::spawn(async {}),
            start_attempt,
        });
        let LifecycleTransition::WaitingForPermit(waiting) = lifecycle.transition() else {
            unreachable!()
        };
        waiting.install_running(RunningWorker {
            handle: tokio::spawn(async {}),
            sender,
            queue: Default::default(),
            waiting_for_command: Default::default(),
            concurrent_agent_permit_held: Default::default(),
            filesystem_activity: Default::default(),
            filesystem_snapshot_slot: Default::default(),
            unload_request: Default::default(),
            idle_since_millis: Default::default(),
            interrupts: Default::default(),
            start_attempt,
            owner_generation_started: false,
        });
        commands
    }

    async fn record_retry(&self, key: InvocationId, history_entries: usize) -> OplogIndex {
        let mut started = crate::services::oplog::retention::test_oplog::invocation_started();
        let OplogEntry::AgentInvocationStarted { invocation_id, .. } = &mut started else {
            unreachable!()
        };
        *invocation_id = key;
        let start = self.oplog.add(started).await.unwrap();
        for _ in 0..history_entries {
            self.oplog.add(OplogEntry::grow_memory(0)).await.unwrap();
        }
        self.oplog
            .add(OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(key),
                AgentError::TransientError("in-function retry".to_string()),
                start,
                None,
                Some(Timestamp::now_utc()),
                Some(start),
            ))
            .await
            .unwrap();
        self.worker
            .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
            .await
            .unwrap();
        start
    }

    async fn stop(self) {
        self.worker
            .state_actor
            .stop_handle()
            .stop_and_wait()
            .await
            .unwrap();
        self.worker.status_flusher.begin_delete().await;
        self.oplog.stop_and_wait().await.unwrap();
        self.shutdown
            .cancel_and_wait_for_tracked(std::time::Duration::from_secs(5))
            .await;
    }
}

/// An oplog that does not read for good fails its agent: the recovery failure of that read adds its
/// error entry, also when a failed resume carries it, as any other recovery failure does. Only a
/// read that failed for a time adds no entry.
#[test]
#[test_r::timeout("60s")]
async fn a_recovery_failure_of_a_permanently_unreadable_oplog_adds_its_error_entry() {
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let tail = resident.oplog.current_oplog_index().await;
    let unreadable = WorkerExecutorError::from(UnreadableOplog::new(
        &worker.agent_id(),
        OplogReadError::of_payload(
            OplogReadSource::Other("queued agent invocation request payload"),
            tail,
            crate::services::oplog::OplogPayloadDownloadError::Corrupt(anyhow::anyhow!(
                "unknown serialization version: 255"
            )),
        ),
    ));
    assert!(matches!(
        unreadable,
        WorkerExecutorError::OplogFailed { .. }
    ));
    worker.record_recovery_failure(&unreadable).await;
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    worker
        .record_recovery_failure(&WorkerExecutorError::failed_to_resume_worker(
            worker.agent_id(),
            unreadable,
        ))
        .await;
    assert_eq!(
        resident.oplog.current_oplog_index().await,
        tail.next().next()
    );
    resident.stop().await;
}

/// A pending invocation is stored while the status fold cannot read, so the published status does
/// not know its key. A result lookup gives the read error of the fold again, instead of reading
/// the key as new; once reads pass, the fold knows the key and the lookup reads it as pending.
#[test]
#[test_r::timeout("60s")]
async fn a_result_lookup_on_a_detached_status_gives_the_read_error() {
    use crate::model::LookupResult;
    use crate::services::oplog::OplogOps;
    use crate::storage::indexed::IndexedStorageError;
    use golem_common::model::AgentInvocationPayload;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::schema::SchemaValue;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0003));
    let (operation, payload) = resident
        .oplog
        .upload_request(AgentInvocationPayload::AgentMethod {
            method_name: "count".into(),
            allow_streams: false,
            input: SchemaValue::Tuple { elements: vec![] }.try_into().unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        })
        .await
        .unwrap();
    let context = InvocationContextStack::fresh_rounded();
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "pending fold read unavailable".into(),
        )));
    resident
        .oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            key,
            Box::new(operation),
            payload,
            context.trace_id.clone(),
            context.trace_states.clone(),
            context.to_oplog_data(),
            Default::default(),
            true,
        ))
        .await
        .unwrap();
    let commit = worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await;
    let published = worker.state_actor.status().await;
    assert!(
        !published
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&key))
            && worker.last_known_status_detached(),
        "the fold must fail: commit {commit:?}, reads {}, detached {}, pending {:?}",
        resident.indexed.reads(),
        worker.last_known_status_detached(),
        published.pending_invocations
    );

    let lookup = worker.lookup_invocation_result(&key).await;
    assert!(
        matches!(&lookup, Err(WorkerExecutorError::RecoveryRequired { details, .. })
            if details.contains("pending fold read unavailable")),
        "{lookup:?}"
    );
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Other(
            "pending fold entry corrupt".into(),
        )));
    let lookup = worker.try_lookup_invocation_result(&key).await;
    assert!(
        matches!(&lookup, Err(WorkerExecutorError::OplogFailed { failure: OplogFailure::Failed { details }, .. })
            if details.contains("pending fold entry corrupt")),
        "{lookup:?}"
    );

    resident.indexed.set_read_error(None);
    assert_eq!(
        worker.try_lookup_invocation_result(&key).await.unwrap(),
        LookupResult::Pending
    );
    assert_eq!(
        worker.lookup_invocation_result(&key).await.unwrap(),
        LookupResult::Pending
    );
    resident.stop().await;
}

/// An automatic update whose commit stored its `PendingUpdate` but whose status after the commit
/// did not read fails with the read error. The caller's retry repairs the status before the
/// duplicate check, finds the stored update, and appends nothing more.
#[test]
#[test_r::timeout("60s")]
async fn a_retried_automatic_update_after_a_failed_report_appends_no_second_update() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let tail = resident.oplog.current_oplog_index().await;
    let target = ComponentRevision::new(2).unwrap();
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "update report unavailable".into(),
        )));
    let first = worker
        .enqueue_automatic_update(target, Caller::anonymous())
        .await;
    resident.indexed.set_read_error(None);
    assert!(
        matches!(&first, Err(error) if matches!(error, WorkerExecutorError::RecoveryRequired { .. })),
        "{first:?}"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());

    let retry = worker
        .enqueue_automatic_update(target, Caller::anonymous())
        .await;
    assert!(
        matches!(&retry, Err(WorkerExecutorError::InvalidRequest { details })
            if details.contains("already in progress")),
        "{retry:?}"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    resident.stop().await;
}

/// A keyless manual update whose commit stored its entry but whose status after the commit did
/// not read fails with the read error, not as a write that did not happen. The stored update
/// wakes the running loop. The repaired status holds the stored update, which the duplicate check
/// of a retried update reads.
#[test]
#[test_r::timeout("60s")]
async fn a_manual_update_after_a_failed_report_is_stored_and_found_by_the_repaired_status() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let tail = resident.oplog.current_oplog_index().await;
    let target = ComponentRevision::new(3).unwrap();
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "manual update report unavailable".into(),
        )));
    let first = worker
        .enqueue_manual_update(target, Caller::anonymous())
        .await;
    resident.indexed.set_read_error(None);
    assert!(
        matches!(&first, Err(error) if matches!(error, WorkerExecutorError::RecoveryRequired { .. })),
        "{first:?}"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let woken = std::iter::from_fn(|| commands.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        woken
            .iter()
            .any(|command| matches!(command, WorkerCommand::WorkAvailable)),
        "the stored update must wake the loop, got {} commands",
        woken.len()
    );
    let status = worker.try_get_repaired_status().await.unwrap();
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.manual_update_target_revision == Some(target)),
        "{:?}",
        status.pending_invocations
    );
    resident.stop().await;
}

/// A simulated crash whose commit stored its `SimulatedCrash` but whose status after the commit
/// did not read still registers its `Restart`, and then fails with the read error. The next
/// simulated crash on the same worker is accepted.
#[test]
#[test_r::timeout("60s")]
async fn a_simulated_crash_after_a_failed_report_still_registers_its_restart() {
    use crate::storage::indexed::IndexedStorageError;
    use crate::worker::WorkerInterruptState;
    use golem_common::model::InterruptKind;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let tail = resident.oplog.current_oplog_index().await;
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "simulated crash report unavailable".into(),
        )));
    let first = worker.simulate_crash(Caller::anonymous()).await;
    resident.indexed.set_read_error(None);
    assert!(
        matches!(&first, Err(WorkerExecutorError::RecoveryRequired { .. })),
        "{first:?}"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::SimulatedCrash { .. }),
        "{recorded:?}"
    );
    assert!(
        matches!(
            &*worker.interrupt_signal.lock().await,
            WorkerInterruptState::Pending(pending) if pending.kind == InterruptKind::Restart
        ),
        "the stored simulated crash must register its restart"
    );

    let next = worker.simulate_crash(Caller::anonymous()).await;
    assert!(next.is_ok(), "{next:?}");
    assert_eq!(
        resident.oplog.current_oplog_index().await,
        tail.next().next()
    );
    resident.stop().await;
}

/// A suspension requested now. The clock moves on before this returns, so a start that takes its
/// resume time later takes a later time.
fn suspension_requested_now() -> Timestamp {
    let requested_at = Timestamp::now_utc();
    while Timestamp::now_utc() <= requested_at {
        std::hint::spin_loop();
    }
    requested_at
}

/// A start that failed publishes its failure before its stop takes the instance lock, so a
/// management resume can still find the generation running. That resume returns the failure,
/// writes no `ResumeRequested` and does not supersede a suspension requested before it. After a
/// start that did not fail, the same resume writes one and supersedes the suspension.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_of_a_running_generation_whose_start_failed_writes_no_resume_requested() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let _commands = resident.install_running().await;
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();

    let failed = worker.startup_attempt.begin(None);
    worker.complete_startup(failed, Err(WorkerExecutorError::runtime("start failed")));
    let refused =
        Worker::start_if_needed_by(worker.clone(), 0, None, Some(requester.clone())).await;
    assert!(
        matches!(&refused, Err(WorkerExecutorError::Runtime { details }) if details == "start failed"),
        "{refused:?}"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    assert!(!worker.resumed_since(suspended_at).await);

    let succeeded = worker.startup_attempt.begin(None);
    worker.complete_startup(succeeded, Ok(()));
    let accepted =
        Worker::start_if_needed_by(worker.clone(), 0, None, Some(requester.clone())).await;
    assert!(matches!(accepted, Ok(None)), "{accepted:?}");
    assert!(worker.resumed_since(suspended_at).await);
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// Resumes a running generation after `refuse` made the start refuse it, and checks that the
/// resume writes no record and does not supersede a suspension requested before it, so the
/// generation still stops for that suspension.
async fn assert_a_refused_resume_does_not_supersede_a_suspension(
    refuse: impl AsyncFnOnce(&ResidentWorker),
) {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let _commands = resident.install_running().await;
    refuse(&resident).await;
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();
    let resume = Worker::start_if_needed_by(
        worker.clone(),
        0,
        None,
        Some(crate::test_callers::sample_caller()),
    )
    .await;
    assert!(resume.is_err(), "{resume:?}");
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    assert!(
        !worker.resumed_since(suspended_at).await,
        "a refused resume must not supersede the suspension"
    );
    resident.stop().await;
}

#[test]
#[test_r::timeout("60s")]
async fn a_resume_of_a_deleting_worker_does_not_supersede_a_suspension() {
    assert_a_refused_resume_does_not_supersede_a_suspension(async |resident| {
        let claimed = resident.worker.instance.lock().await.claim_deletion();
        assert!(claimed.is_some());
    })
    .await;
}

#[test]
#[test_r::timeout("60s")]
async fn a_resume_of_a_retired_generation_does_not_supersede_a_suspension() {
    assert_a_refused_resume_does_not_supersede_a_suspension(async |resident| {
        resident.worker.owner_retirement_requested.cancel()
    })
    .await;
}

/// The monthly monitor of a running generation records its cleanup failure while the generation
/// still runs, and suspends the generation in the same step (`fail_monthly_monitor`).
#[test]
#[test_r::timeout("60s")]
async fn a_resume_after_a_monthly_cleanup_failure_does_not_supersede_a_suspension() {
    assert_a_refused_resume_does_not_supersede_a_suspension(async |resident| {
        *resident.worker.monthly_window.lock().unwrap() = Some(
            crate::worker::monthly_limits::MonthlyWindowTarget::failed_cleanup(
                uuid::Uuid::new_v4(),
                WorkerExecutorError::runtime("monthly window cleanup failed"),
            ),
        );
    })
    .await;
}

/// The storage refuses the commit of the `ResumeRequested`, as it refuses the writes of an
/// executor that lost the shard. The refused entry keeps the index it was given, but it is not
/// stored.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_whose_record_does_not_commit_does_not_supersede_a_suspension() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let suspended_at = suspension_requested_now();
    resident.indexed.fence_next_append_many();
    let resume = Worker::start_if_needed_by(
        worker.clone(),
        0,
        None,
        Some(crate::test_callers::sample_caller()),
    )
    .await;
    assert!(resume.is_err(), "{resume:?}");
    assert!(
        !worker.resumed_since(suspended_at).await,
        "a resume whose record did not commit must not supersede the suspension"
    );
    assert!(commands.try_recv().is_err());
    resident.stop().await;
}

/// A management resume whose request the client drops while the start waits for the instance
/// lock still finishes, because the start runs in its own task (`start_for_resume`). Once the
/// lock is free, it commits the `ResumeRequested` with its requester, supersedes a suspension
/// requested before it and wakes the running loop.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_dropped_while_it_waits_for_the_instance_lock_still_takes_effect() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();
    let lifecycle = worker.instance.lock().await;
    let mut resume = Box::pin(worker.clone().start_for_resume(requester.clone()));
    assert!(futures::poll!(resume.as_mut()).is_pending());
    drop(resume);
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    assert!(!worker.resumed_since(suspended_at).await);
    drop(lifecycle);

    let woken = tokio::time::timeout(std::time::Duration::from_secs(10), commands.recv()).await;
    assert!(
        matches!(woken, Ok(Some(WorkerCommand::WorkAvailable))),
        "the dropped resume must still wake the loop"
    );
    assert!(worker.resumed_since(suspended_at).await);
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A suspension that the loop decides while an accepted management resume commits its
/// `ResumeRequested` goes ahead, because the resume has not published its time yet. The resume
/// holds the instance lock until it published, so the stop of that suspension takes the lock
/// after the publish, and its recheck (`restart_if_resumed_since`) sees the resume and starts
/// the agent again. Once the resume returns, it supersedes the suspension.
#[test]
#[test_r::timeout("60s")]
async fn a_suspension_decided_while_a_resume_commits_its_record_goes_ahead() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();
    let (held, release) = resident.indexed.pause_next_append_many();
    let resume = tokio::spawn(Worker::start_if_needed_by(
        worker.clone(),
        0,
        None,
        Some(requester.clone()),
    ));
    held.await.unwrap();

    assert!(
        !worker.resumed_since(suspended_at).await,
        "the suspension goes ahead while the resume commits its record"
    );
    assert!(
        worker.instance.try_lock().is_err(),
        "the stop of the suspension waits for the resume to publish"
    );

    release.send(()).unwrap();
    let accepted = resume.await.unwrap();
    assert!(matches!(accepted, Ok(None)), "{accepted:?}");
    assert!(worker.resumed_since(suspended_at).await);
    assert!(matches!(
        commands.try_recv(),
        Ok(WorkerCommand::WorkAvailable)
    ));
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// An activator that starts its one worker again for each `Resume` delivered to it, as the default
/// activator starts the cached worker of the agent, and reports what each start returned.
struct RestartingActivator {
    worker: Arc<Worker<crate::workerctx::default::Context>>,
    starts: tokio::sync::mpsc::UnboundedSender<Result<Option<uuid::Uuid>, WorkerExecutorError>>,
}

#[async_trait::async_trait]
impl crate::services::worker_activator::WorkerActivator<crate::workerctx::default::Context>
    for RestartingActivator
{
    async fn active_worker_fingerprint(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Option<golem_common::model::AgentFingerprint> {
        unreachable!()
    }

    async fn worker_is_cached(&self, _owned_agent_id: &OwnedAgentId) -> bool {
        unreachable!()
    }

    async fn activate_worker(
        &self,
        _owned_agent_id: &OwnedAgentId,
    ) -> Result<(), WorkerExecutorError> {
        unreachable!()
    }

    async fn archive_oplog(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _expected_fingerprint: Option<golem_common::model::AgentFingerprint>,
        _last_oplog_index: OplogIndex,
        _wait: crate::services::oplog::ArchiveWait,
    ) -> Result<Option<bool>, WorkerExecutorError> {
        unreachable!()
    }

    async fn delete_finished_invocation(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: golem_common::model::AgentFingerprint,
    ) -> Result<Option<jiff::Timestamp>, WorkerExecutorError> {
        unreachable!()
    }

    async fn expire_durable_stream_session(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _target_agent_fingerprint: golem_common::model::AgentFingerprint,
        _public_session_id: String,
        _session_key: InvocationId,
        _expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError> {
        unreachable!()
    }

    async fn get_or_create_suspended(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _worker_env: Option<Vec<(String, String)>>,
        _worker_agent_config: Vec<golem_common::model::agent::AgentConfigEntryDto>,
        _component_revision: Option<ComponentRevision>,
        _parent: Option<golem_common::model::AgentId>,
        _invocation_context: &golem_common::model::invocation_context::InvocationContextStack,
        _caller: Caller,
        _create_intent: crate::worker::CreateIntent,
    ) -> Result<Arc<Worker<crate::workerctx::default::Context>>, WorkerExecutorError> {
        unreachable!()
    }

    async fn get_or_create_running(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _worker_env: Option<Vec<(String, String)>>,
        _worker_agent_config: Vec<golem_common::model::agent::AgentConfigEntryDto>,
        _component_revision: Option<ComponentRevision>,
        _parent: Option<golem_common::model::AgentId>,
        _invocation_context: &golem_common::model::invocation_context::InvocationContextStack,
        _caller: Caller,
    ) -> Result<Arc<Worker<crate::workerctx::default::Context>>, WorkerExecutorError> {
        unreachable!()
    }

    async fn enqueue_exact_existing(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: golem_common::model::AgentFingerprint,
        delivery: crate::services::worker_activator::ExactExistingDelivery,
    ) -> Result<bool, WorkerExecutorError> {
        assert_eq!(owned_agent_id, &self.worker.owned_agent_id);
        assert_eq!(
            expected_fingerprint,
            self.worker.get_initial_worker_metadata().fingerprint
        );
        assert!(matches!(
            delivery,
            crate::services::worker_activator::ExactExistingDelivery::Resume
        ));
        let started = Worker::start_if_needed(self.worker.clone()).await;
        let _ = self.starts.send(started.clone());
        started.map(|_| true)
    }

    async fn enqueue_oplog_processor(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _component_id: golem_common::model::component::ComponentId,
        _component_revision: ComponentRevision,
        _invocation: golem_common::model::AgentInvocation,
    ) -> Result<(), WorkerExecutorError> {
        unreachable!()
    }
}

/// Waits for the `WorkerLoaded` of `start_attempt` and returns its result.
async fn loaded(
    events: &mut crate::services::events::EventsSubscription,
    start_attempt: uuid::Uuid,
) -> Result<(), WorkerExecutorError> {
    within_five_seconds(
        "the start attempt publishes its result",
        events.wait_for(|event| match event {
            crate::services::events::Event::WorkerLoaded {
                start_attempt: loaded,
                result,
                ..
            } if *loaded == start_attempt => Some(result.clone()),
            _ => None,
        }),
    )
    .await
    .unwrap()
}

/// A suspension during instantiation whose `resumed_since` check runs while an accepted
/// management resume commits its record still stops the generation. The test holds the resume
/// time that the check reads until the resume's commit is held, so the check finds no resume.
/// The resume holds the instance lock until it publishes, so the stop takes the lock after the
/// publish, and the recheck after the stop (`restart_if_resumed_since`) starts the agent again.
/// The resume's own wake goes to the loop that stops, and nothing else wakes the agent.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_published_after_a_suspension_during_instantiation_starts_the_agent_again() {
    use crate::services::HasEvents;

    // The loop's `Suspend` is written by its commit, so a status read after that commit proves
    // that the commit ended.
    let resident = ResidentWorker::start_buffered().await;
    let worker = &resident.worker;
    let (starts_sender, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let activator = Arc::new(RestartingActivator {
        worker: worker.clone(),
        starts: starts_sender,
    });
    resident.activator.set(activator.clone());
    // No compute is left this month, so each instantiation of the durable agent suspends.
    assert!(worker.resource_entry.apply_monthly_snapshot_for_test(
        1,
        golem_service_base::model::MonthlyResourcePolicy {
            period: golem_common::model::account_usage::AccountUsagePeriod::current(),
            mode: golem_common::model::account_usage::MonthlyUsageMode::HardLimit,
            available_fuel: 0,
            available_memory_gb_seconds: u64::MAX,
            available_memory_byte_nanoseconds_remainder: 0,
            available_durable_storage_byte_seconds: u64::MAX,
            available_durable_storage_byte_nanoseconds_remainder: 0,
            available_ephemeral_storage_byte_seconds: u64::MAX,
            available_ephemeral_storage_byte_nanoseconds_remainder: 0,
        },
        0,
    ));
    assert!(
        worker
            .resource_entry
            .monthly_resource_capacity(golem_common::model::agent::AgentMode::Durable)
            .is_err(),
        "no compute is left this month"
    );
    let mut events = worker.events().subscribe();
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;

    let (suspending, release_suspension) = resident.indexed.pause_next_append_many();
    let first = within_five_seconds(
        "the unloaded agent starts",
        Worker::start_if_needed(worker.clone()),
    )
    .await
    .unwrap()
    .expect("the unloaded agent starts");
    within_five_seconds("the loop commits its suspension", suspending)
        .await
        .unwrap();
    // The loop took the time of its suspension before it commits the `Suspend`. The resume takes
    // a later time.
    let suspension_committing = Timestamp::now_utc();
    while Timestamp::now_utc() <= suspension_committing {
        std::hint::spin_loop();
    }
    // The loop checks for a resume only once this guard is released.
    let resume_check = worker.last_resume_request.lock().await;
    release_suspension.send(()).unwrap();
    // A status read waits behind the loop's commit, so the `Suspend` is stored before the resume
    // adds its record.
    within_five_seconds(
        "the commit of the suspension ends",
        worker.state_actor.status(),
    )
    .await;
    let (resume_committing, release_resume) = resident.indexed.pause_next_append_many();
    let resume = tokio::spawn(worker.clone().start_for_resume(requester.clone()));
    within_five_seconds("the resume commits its record", resume_committing)
        .await
        .unwrap();
    drop(resume_check);
    assert!(
        loaded(&mut events, first).await.is_ok(),
        "the loop found no resume since its suspension and stops for it"
    );

    release_resume.send(()).unwrap();
    let resumed = within_five_seconds("the resume returns", resume)
        .await
        .unwrap();
    assert!(resumed.is_ok(), "{resumed:?}");
    let restarted = tokio::time::timeout(std::time::Duration::from_secs(10), starts.recv())
        .await
        .expect("the recheck after the stop starts the agent again")
        .unwrap();
    let second = match restarted {
        Ok(Some(second)) => second,
        other => panic!("the stopped agent starts again: {other:?}"),
    };
    assert_ne!(second, first);
    assert!(
        loaded(&mut events, second).await.is_ok(),
        "the agent started again suspends again for the exhausted month"
    );

    let suspension = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(suspension, OplogEntry::Suspend { .. }),
        "{suspension:?}"
    );
    let recorded = resident.oplog.read(tail.next().next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    let again = resident
        .oplog
        .read(tail.next().next().next())
        .await
        .unwrap();
    assert!(matches!(again, OplogEntry::Suspend { .. }), "{again:?}");
    within_five_seconds("the agent started again stops", async {
        while !matches!(
            worker.instance.lock().await.state(),
            WorkerInstance::Unloaded { .. }
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    resident.stop().await;
}

/// Two starts can publish their resumes in the other order than they took their times, as when
/// both wait for a stop and take the instance lock again in another order. The later time stays
/// published, so a suspension requested between the two times is still superseded.
#[test]
#[test_r::timeout("60s")]
async fn an_older_resume_published_last_keeps_the_newer_resume() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let later_than_creation = Timestamp::now_utc().to_millis() + 60_000;
    let earlier_resume = Timestamp::from(later_than_creation);
    let suspended_at = Timestamp::from(later_than_creation + 1);
    let later_resume = Timestamp::from(later_than_creation + 2);

    worker.publish_resume(later_resume).await;
    worker.publish_resume(earlier_resume).await;

    assert!(
        worker.resumed_since(suspended_at).await,
        "the older publish must not hide the newer resume"
    );
    resident.stop().await;
}

/// A management resume whose `ResumeRequested` the commit stored, but whose status after the
/// commit did not read, still takes its effect: it supersedes a suspension requested before it
/// and wakes the running loop. It then returns the read error.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_whose_stored_record_is_not_reported_still_takes_effect() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "resume report unavailable".into(),
        )));
    let resume = Worker::start_if_needed_by(worker.clone(), 0, None, Some(requester.clone())).await;
    resident.indexed.set_read_error(None);
    assert!(
        matches!(&resume, Err(WorkerExecutorError::RecoveryRequired { .. })),
        "{resume:?}"
    );
    assert!(worker.resumed_since(suspended_at).await);
    assert!(matches!(
        commands.try_recv(),
        Ok(WorkerCommand::WorkAvailable)
    ));
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A management resume whose request is dropped while it commits its `ResumeRequested` still
/// completes: the stored record gets its effect, so the resume supersedes a suspension requested
/// before it and wakes the running loop.
#[test]
#[test_r::timeout("60s")]
async fn a_resume_dropped_while_it_commits_its_record_still_takes_effect() {
    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let mut commands = resident.install_running().await;
    let requester = crate::test_callers::sample_caller();
    let tail = resident.oplog.current_oplog_index().await;
    let suspended_at = suspension_requested_now();
    let (held, release) = resident.indexed.pause_next_append_many();
    let mut resume = Box::pin(worker.clone().start_for_resume(requester.clone()));
    tokio::select! {
        biased;
        _ = held => {},
        result = resume.as_mut() => panic!("the resume returned before its commit: {result:?}"),
    }
    drop(resume);
    release.send(()).unwrap();

    let woken = tokio::time::timeout(std::time::Duration::from_secs(10), commands.recv()).await;
    assert!(
        matches!(woken, Ok(Some(WorkerCommand::WorkAvailable))),
        "the dropped resume must still wake the loop"
    );
    assert!(worker.resumed_since(suspended_at).await);
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::ResumeRequested { requester: stored, .. } if **stored == requester),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A simulated crash whose request is dropped after its first poll still completes: it stores
/// one `SimulatedCrash` and registers its `Restart`.
#[test]
#[test_r::timeout("60s")]
async fn a_dropped_simulated_crash_request_still_registers_its_restart() {
    use crate::worker::WorkerInterruptState;
    use futures::FutureExt;
    use golem_common::model::InterruptKind;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let tail = resident.oplog.current_oplog_index().await;
    let _ = worker.simulate_crash(Caller::anonymous()).now_or_never();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !matches!(
            &*worker.interrupt_signal.lock().await,
            WorkerInterruptState::Pending(pending) if pending.kind == InterruptKind::Restart
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the dropped simulated crash must register its restart");
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::SimulatedCrash { .. }),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A recovery failure that is not a read and that names its retry point adds its error entry,
/// also when the error history does not read: the history is read only for a retry point. A
/// recovery failure without a retry point needs the history, so it adds no entry while the
/// history does not read.
#[test]
#[test_r::timeout("60s")]
async fn a_recovery_failure_reads_the_history_only_without_a_retry_point() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    worker
        .record_recovery_failure(&WorkerExecutorError::recovery_required(
            "the component download did not answer",
        ))
        .await;
    let tail = resident.oplog.current_oplog_index().await;
    assert_eq!(
        worker.get_last_known_status().await.last_error_kind,
        Some(OplogErrorKind::Recovery)
    );
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "error history unavailable".into(),
        )));
    let reads = resident.indexed.reads();

    worker
        .record_recovery_failure(&WorkerExecutorError::recovery_required(
            "the component download did not answer again",
        ))
        .await;
    assert!(
        resident.indexed.reads() > reads,
        "the history read must reach storage"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail);

    let retry_point = OplogIndex::from_u64(1);
    worker
        .record_recovery_failure(&WorkerExecutorError::recovery_required_from(
            "the component download failed at a known point",
            retry_point,
        ))
        .await;
    resident.indexed.set_read_error(None);
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::Error { retry_from, .. } if *retry_from == retry_point),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A recovery failure without a retry point is recorded at the current index when the error
/// history fails for good: the agent fails, and no read waits for a history that never reads.
#[test]
#[test_r::timeout("60s")]
async fn a_recovery_failure_over_a_history_that_fails_for_good_is_recorded_at_the_current_index() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    worker
        .record_recovery_failure(&WorkerExecutorError::recovery_required(
            "the component download did not answer",
        ))
        .await;
    let tail = resident.oplog.current_oplog_index().await;
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Other(
            "error history entry has version 254".into(),
        )));
    let reads = resident.indexed.reads();

    worker
        .record_recovery_failure(&WorkerExecutorError::recovery_required(
            "the component download did not answer again",
        ))
        .await;
    let history_read = resident.indexed.reads() > reads;
    resident.indexed.set_read_error(None);

    assert!(history_read, "the history read must reach storage");
    assert_eq!(resident.oplog.current_oplog_index().await, tail.next());
    let recorded = resident.oplog.read(tail.next()).await.unwrap();
    assert!(
        matches!(&recorded, OplogEntry::Error { retry_from, .. } if *retry_from == tail),
        "{recorded:?}"
    );
    resident.stop().await;
}

/// A failed agent whose error history does not read refuses new work with the read error, not
/// with a made-up prior failure.
#[test]
#[test_r::timeout("60s")]
async fn a_failed_agent_with_an_unreadable_history_refuses_with_the_read_error() {
    use crate::storage::indexed::IndexedStorageError;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    worker
        .record_recovery_failure(&WorkerExecutorError::invalid_request(
            "the constructor parameters do not decode",
        ))
        .await;
    let status = worker.get_last_known_status().await;
    assert_eq!(status.status, AgentStatus::Failed);
    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "error history unavailable".into(),
        )));

    let refused = Worker::<crate::workerctx::default::Context>::ensure_not_failed(
        &worker.deps,
        &worker.owned_agent_id,
        worker.agent_mode(),
        &status,
    )
    .await;
    resident.indexed.set_read_error(None);

    assert!(
        matches!(&refused, Err(WorkerExecutorError::RecoveryRequired { details, .. })
            if details.contains("error history unavailable")),
        "{refused:?}"
    );
    resident.stop().await;
}

/// A terminal standalone owner whose own invocation is still pending reports a read of its error
/// history that failed for a time as the read error of the lookup, not as the completed result of
/// that invocation.
#[test]
#[test_r::timeout("60s")]
async fn a_terminal_standalone_owner_with_an_unanswered_error_history_has_no_completed_result() {
    use crate::model::LookupResult;
    use crate::services::oplog::OplogOps;
    use crate::storage::indexed::IndexedStorageError;
    use golem_common::model::AgentInvocationPayload;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::schema::SchemaValue;

    let key = InvocationId(uuid::Uuid::from_u128(0x1628_00f5));
    let resident = ResidentWorker::start_standalone(key).await;
    let worker = &resident.worker;
    let (operation, payload) = resident
        .oplog
        .upload_request(AgentInvocationPayload::AgentMethod {
            method_name: "run".into(),
            allow_streams: false,
            input: SchemaValue::Tuple { elements: vec![] }.try_into().unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        })
        .await
        .unwrap();
    let context = InvocationContextStack::fresh_rounded();
    resident
        .oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            key,
            Box::new(operation),
            payload,
            context.trace_id.clone(),
            context.trace_states.clone(),
            context.to_oplog_data(),
            Default::default(),
            true,
        ))
        .await
        .unwrap();
    worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    worker
        .record_recovery_failure(&WorkerExecutorError::invalid_request(
            "the standalone owner does not start",
        ))
        .await;
    let status = worker.get_last_known_status().await;
    assert_eq!(status.status, AgentStatus::Failed);
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&key)),
        "the owner's invocation stays pending"
    );

    resident
        .indexed
        .set_read_error(Some(IndexedStorageError::Transient(
            "error history unavailable".into(),
        )));
    let unanswered = worker.try_lookup_invocation_result(&key).await;
    resident.indexed.set_read_error(None);
    let answered = worker.try_lookup_invocation_result(&key).await;

    assert!(
        matches!(&unanswered, Err(WorkerExecutorError::RecoveryRequired { details, .. })
            if details.contains("error history unavailable")),
        "a read that failed for a time is not a completed result: {unanswered:?}"
    );
    assert!(
        matches!(&answered, Ok(LookupResult::Complete(Err(_)))),
        "the readable error history completes the owner's invocation: {answered:?}"
    );
    resident.stop().await;
}

/// A resident worker with one recent result whose index records a withdrawal of `key` over an
/// older entry of the key: a success when `older_success`, else a cancellation. The older entry
/// leaves the recent results before the withdrawal, so the index is not exact-complete. Returns
/// the worker, the older entry and the withdrawal.
async fn evicted_withdrawal(
    key: InvocationId,
    older_success: bool,
) -> (ResidentWorker, OplogIndex, OplogIndex) {
    use golem_common::model::InvocationEnd;

    let resident = ResidentWorker::start_with(|config| {
        config.invocation_results.recent_capacity = 1;
        config.invocation_results.bloom_bits = 128;
        config.invocation_results.bloom_hashes = 3;
    })
    .await;
    let older = resident
        .oplog
        .add(if older_success {
            OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id: key,
                result: golem_common::model::oplog::FinishedResult::Payload(
                    OplogPayload::SerializedInline {
                        bytes: golem_common::serialization::serialize(&cached_output(42).result)
                            .unwrap(),
                        cached: None,
                    },
                ),
                method_name: Some("count".into()),
                consumed_fuel: 0,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement: false,
            }
        } else {
            OplogEntry::CancelPendingInvocation {
                timestamp: Timestamp::now_utc(),
                invocation_id: key,
                requester: None,
                removal_reason: None,
            }
        })
        .await
        .unwrap();
    futures::stream::iter(1..=3u128)
        .for_each(|n| {
            let oplog = resident.oplog.clone();
            async move {
                oplog
                    .add(OplogEntry::CancelPendingInvocation {
                        timestamp: Timestamp::now_utc(),
                        invocation_id: InvocationId(uuid::Uuid::from_u128(n)),
                        requester: None,
                        removal_reason: None,
                    })
                    .await
                    .unwrap();
            }
        })
        .await;
    let withdrawal = resident
        .oplog
        .add(OplogEntry::CancelPendingInvocation {
            timestamp: Timestamp::now_utc(),
            invocation_id: key,
            requester: None,
            removal_reason: None,
        })
        .await
        .unwrap();
    resident
        .worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    let status = resident.worker.try_get_repaired_status().await.unwrap();
    assert!(!status.invocation_results.is_exact_complete());
    assert_eq!(
        status
            .invocation_results
            .position(&key)
            .map(|position| (position.terminal, position.end)),
        Some((withdrawal, InvocationEnd::Withdrawn)),
        "the fold records the withdrawal of the evicted key"
    );
    (resident, older, withdrawal)
}

/// The invocation loop withdraws a queued duplicate of a key that already has a result. With one
/// recent result, the result of the key leaves the recent results before the withdrawal, so the
/// fold records the withdrawal and the lookup reads the older result from the result index. An
/// older success outranks the withdrawal. An older cancellation does not: the withdrawal stays the
/// answer, at its own entry.
#[test]
#[test_r::timeout("60s")]
async fn a_withdrawal_over_an_evicted_result_gives_way_only_to_an_older_success() {
    use crate::model::LookupResult;

    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0303));
    let cases = futures::stream::iter([true, false])
        .then(|older_success| async move {
            let (resident, older, withdrawal) = evicted_withdrawal(key, older_success).await;
            let worker = &resident.worker;
            let status = worker.try_get_repaired_status().await.unwrap();
            let looked_up = worker.try_lookup_invocation_result(&key).await.unwrap();
            let cached_at = worker
                .hydrated_invocation_results
                .read()
                .await
                .get_valid(&key, &status)
                .map(|(_, index)| index);
            resident.stop().await;
            (older_success, older, withdrawal, looked_up, cached_at)
        })
        .collect::<Vec<_>>()
        .await;

    cases
        .into_iter()
        .for_each(|(older_success, older, withdrawal, looked_up, cached_at)| {
            if older_success {
                assert!(
                    matches!(&looked_up, LookupResult::Complete(Ok(output))
                        if output.result == cached_output(42).result),
                    "an older success outranks the withdrawal: {looked_up:?}"
                );
                assert_eq!(cached_at, Some(older));
            } else {
                assert!(
                    matches!(
                        &looked_up,
                        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
                    ),
                    "an older cancellation leaves the withdrawal the answer: {looked_up:?}"
                );
                assert_eq!(
                    cached_at,
                    Some(withdrawal),
                    "the answer is the withdrawal at its own entry, not the older cancellation"
                );
            }
        });
}

/// Only an index that is not exact-complete reads the older result of a withdrawn key from the
/// persisted result index. When that index read fails, a lookup of the withdrawal over an evicted
/// success fails with the typed lookup error: it is not the cancellation, a miss or the older
/// success. A cancellation in an exact-complete index is the answer without an index read.
#[test]
#[test_r::timeout("60s")]
async fn a_lookup_reads_the_older_result_of_a_withdrawal_only_while_the_index_is_incomplete() {
    use crate::model::LookupResult;
    use crate::storage::keyvalue::KeyValueStorageError;

    const INDEX_READ: &str = "lookup_invocation_result_index";
    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0305));

    let (incomplete, _, withdrawal) = evicted_withdrawal(key, true).await;
    incomplete.kv_faults.fail(
        INDEX_READ,
        2,
        KeyValueStorageError::Other("result index outage".into()),
    );
    let failed = incomplete.worker.try_lookup_invocation_result(&key).await;
    assert!(
        matches!(&failed, Err(error) if matches!(error, WorkerExecutorError::RecoveryRequired { .. })
            && format!("{error:?}").contains("invocation result index")),
        "the failed read of the result index is the error of the lookup: {failed:?}"
    );
    assert_eq!(incomplete.oplog.current_oplog_index().await, withdrawal);
    incomplete.stop().await;

    let complete = ResidentWorker::start().await;
    let cancelled = complete
        .oplog
        .add(OplogEntry::CancelPendingInvocation {
            timestamp: Timestamp::now_utc(),
            invocation_id: key,
            requester: None,
            removal_reason: None,
        })
        .await
        .unwrap();
    complete
        .worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    let status = complete.worker.try_get_repaired_status().await.unwrap();
    assert!(status.invocation_results.is_exact_complete());
    let index_reads = complete.kv_faults.calls(INDEX_READ);
    complete.kv_faults.fail(
        INDEX_READ,
        2,
        KeyValueStorageError::Other("result index outage".into()),
    );
    let answered = complete.worker.try_lookup_invocation_result(&key).await;
    assert!(
        matches!(
            &answered,
            Ok(LookupResult::Complete(Err(
                WorkerExecutorError::InvocationCancelled
            )))
        ),
        "an exact-complete index answers with the cancellation: {answered:?}"
    );
    assert_eq!(
        complete.kv_faults.calls(INDEX_READ),
        index_reads,
        "an exact-complete index does not read the persisted result index"
    );
    assert_eq!(complete.oplog.current_oplog_index().await, cancelled);
    complete.stop().await;
}

/// Looks up the withdrawn key of [`evicted_withdrawal`] with both reads of the result index
/// failing. The first read is held after the lookup observed the status, and the worker is
/// retired for a lost shard there when `lose_shard`.
async fn failed_result_read_after_the_status(
    lose_shard: bool,
) -> Result<crate::model::LookupResult, WorkerExecutorError> {
    use crate::storage::keyvalue::KeyValueStorageError;

    const INDEX_READ: &str = "lookup_invocation_result_index";
    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0307));
    let (resident, _, _) = evicted_withdrawal(key, true).await;
    let held = resident.kv_faults.gate_next(
        INDEX_READ,
        KeyValueStorageError::Other("result index outage".into()),
    );
    resident.kv_faults.fail(
        INDEX_READ,
        1,
        KeyValueStorageError::Other("result index outage".into()),
    );
    let lookup = tokio::spawn({
        let worker = resident.worker.clone();
        async move { worker.try_lookup_invocation_result(&key).await }
    });
    held.entered().await;
    if lose_shard {
        assert!(
            resident
                .worker
                .retire_if_shard_lost(&WorkerExecutorError::Interrupted {
                    kind: InterruptKind::ShardLost,
                })
        );
    }
    held.release();
    let looked_up = lookup.await.unwrap();
    resident.stop().await;
    looked_up
}

/// A lookup that already observed the status and then fails to read an uncached result answers
/// with the routing miss when the shard moved meanwhile, so the caller retries on the shard's new
/// owner. Without the lost shard, the same failed read is the lookup's own error.
#[test]
#[test_r::timeout("60s")]
async fn a_failed_result_read_after_a_lost_shard_is_the_routing_miss() {
    let moved = failed_result_read_after_the_status(true).await;
    let stayed = failed_result_read_after_the_status(false).await;

    assert!(
        matches!(&moved, Err(WorkerExecutorError::ShardingNotReady)),
        "the read failed after the shard moved: {moved:?}"
    );
    assert!(
        matches!(&stayed, Err(WorkerExecutorError::RecoveryRequired { details, .. })
            if details.contains("invocation result index")),
        "the read failed while this executor owns the shard: {stayed:?}"
    );
}

/// An output of a method, as a result cache holds it.
fn cached_output(value: u32) -> AgentInvocationOutput {
    AgentInvocationOutput {
        result: AgentInvocationResult::AgentMethod {
            output: golem_common::schema::SchemaValue::U32(value),
        },
        consumed_fuel: None,
        invocation_status: None,
        component_revision: None,
        agent_id: None,
        idempotency_key: None,
        oplog_index: None,
        agent_fingerprint: None,
        background_failure: None,
    }
}

/// Waits for `operation` for at most five seconds, so that a wait that never ends fails the test
/// with `what` instead of a timeout of the test.
async fn within_five_seconds<T>(what: &str, operation: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), operation)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

/// A wait for the initialization of a running agent ends with the notification of its waiters
/// when no recorded result proves the outcome. A wait that the agent interrupted before it
/// recorded a result ends as interrupted, and a wait whose notification is an error ends with
/// that error. Neither waits again, and neither is a constructor
/// success, also when the agent records a success after the interrupted wait ended.
#[test]
#[test_r::timeout("60s")]
async fn an_initialization_wait_without_a_recorded_result_ends_with_its_notification() {
    use crate::services::events::Event;

    let resident = ResidentWorker::start().await;
    let worker = resident.worker.clone();
    let _commands = resident.install_running().await;
    let key = InvocationId::constructor(worker.initial_worker_metadata.fingerprint);
    let tail = resident.oplog.current_oplog_index().await;
    let generation = worker
        .try_get_repaired_status()
        .await
        .unwrap()
        .invocation_results
        .revert_generation();

    let unavailable = WorkerExecutorError::recovery_required("primary read timed out");
    let waiting = tokio::spawn(worker.clone().await_initialization());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    worker.events().publish(Event::InvocationCompleted {
        agent_id: worker.agent_id(),
        idempotency_key: key,
        result: Box::new(Err(unavailable.clone())),
    });
    assert_eq!(
        within_five_seconds(
            "a wait whose notification is a read error must end with it",
            waiting
        )
        .await
        .unwrap(),
        Err(unavailable)
    );

    worker.hydrated_invocation_results.write().await.insert(
        key,
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Trap {
                trap_type: TrapType::Interrupt(InterruptKind::Interrupt(Timestamp::now_utc())),
                stderr: String::new(),
            }),
        },
        generation,
        tail,
    );
    let waiting = tokio::spawn(worker.clone().await_initialization());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        waiting.is_finished(),
        "an interrupted wait must end at once, not wait again"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    // A success that the agent records later does not replace the interruption of the wait.
    resident
        .oplog
        .add(OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::now_utc(),
            invocation_id: key,
            result: golem_common::model::oplog::FinishedResult::Payload(
                OplogPayload::SerializedInline {
                    bytes: golem_common::serialization::serialize(
                        &AgentInvocationResult::AgentInitialization,
                    )
                    .unwrap(),
                    cached: None,
                },
            ),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        })
        .await
        .unwrap();
    worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    let interrupted = within_five_seconds("the wait must end", waiting)
        .await
        .unwrap();
    assert!(
        matches!(
            interrupted,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::Interrupt(_)
            })
        ),
        "the wait ends as interrupted: {interrupted:?}"
    );
    resident.stop().await;
}

/// A wait for an initialization whose result the agent recorded ends at once with the success,
/// before it starts the agent or waits for a notification. A failure notification that arrives
/// later does not replace the recorded success.
#[test]
#[test_r::timeout("60s")]
async fn an_initialization_wait_with_a_recorded_result_ends_at_once() {
    use crate::services::events::Event;

    let resident = ResidentWorker::start().await;
    let worker = resident.worker.clone();
    let _commands = resident.install_running().await;
    let key = InvocationId::constructor(worker.initial_worker_metadata.fingerprint);
    resident
        .oplog
        .add(OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::now_utc(),
            invocation_id: key,
            result: golem_common::model::oplog::FinishedResult::Payload(
                OplogPayload::SerializedInline {
                    bytes: golem_common::serialization::serialize(
                        &AgentInvocationResult::AgentInitialization,
                    )
                    .unwrap(),
                    cached: None,
                },
            ),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        })
        .await
        .unwrap();
    worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    assert_eq!(
        worker.recorded_initialization_result(&key).await,
        Ok(true),
        "the recorded initialization success is the result of the initialization"
    );
    let waiting = tokio::spawn(worker.clone().await_initialization());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    worker.events().publish(Event::InvocationCompleted {
        agent_id: worker.agent_id(),
        idempotency_key: key,
        result: Box::new(Err(WorkerExecutorError::runtime("constructor failed"))),
    });
    assert_eq!(
        within_five_seconds("a recorded initialization must end the wait", waiting)
            .await
            .unwrap(),
        Ok(())
    );
    resident.stop().await;
}

/// A queued method that starts a durable stream session, sent again after the agent retained its
/// attachment, reuses that attachment when it repeats the attempt and is an attempt conflict when
/// it is another attempt. Neither appends an invocation or an attachment again.
#[test]
#[test_r::timeout("60s")]
async fn a_repeated_queued_stream_method_reuses_its_attachment_and_refuses_another_attempt() {
    use golem_common::model::durable_stream::AttemptId;

    let resident = ResidentWorker::start().await;
    let worker = resident.worker.clone();
    let _commands = resident.install_running().await;
    let invocation = AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: InvocationId(uuid::Uuid::from_u128(0x1628_0242)),
        method_name: "count".into(),
        allow_streams: true,
        input: golem_common::schema::SchemaValue::Record { fields: Vec::new() }
            .try_into()
            .unwrap(),
        invocation_context: golem_common::model::invocation_context::InvocationContextStack::fresh(
        ),
        caller: golem_common::model::caller::Caller::anonymous(),
        scope_card: None,
    };
    let acceptance = crate::grpc::capture_session_acceptance(
        &golem_api_grpc::proto::golem::worker::InvocationStart::default(),
        8,
    )
    .unwrap();
    let attempt = AttemptId(uuid::Uuid::new_v4());
    let accept = |attempt| {
        let worker = worker.clone();
        let invocation = invocation.clone();
        let acceptance = acceptance.clone();
        async move {
            let (committed, notified) = tokio::sync::oneshot::channel();
            let accepted = worker
                .accept_queued_method(invocation, acceptance, attempt, committed, None)
                .await;
            (accepted, notified.await.is_ok())
        }
    };

    let (first, first_committed) = accept(attempt).await;
    let (attached, replayed) = first.unwrap();
    assert!(!replayed && first_committed);
    let tail = resident.oplog.current_oplog_index().await;

    let (again, again_committed) = accept(attempt).await;
    assert_eq!(
        again.unwrap(),
        (attached, true),
        "the same attempt reuses the retained attachment"
    );
    assert!(again_committed);

    let (other, other_committed) = accept(AttemptId(uuid::Uuid::new_v4())).await;
    assert!(
        matches!(&other, Err(WorkerExecutorError::InvalidRequest { details })
            if details.starts_with("AttemptConflict:")),
        "another attempt conflicts with the retained attachment: {other:?}"
    );
    assert!(!other_committed);
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    resident.stop().await;
}

/// A durable session start sent again after the agent prepared its session reuses the prepared
/// attempt when it repeats that attempt, and is an attempt conflict when it is another attempt.
/// A stored execution configuration that does not decode is a read error, not a conflict. None of
/// them prepares the session or appends an invocation again.
#[test]
#[test_r::timeout("60s")]
async fn a_repeated_durable_session_start_reuses_its_prepared_attempt_and_refuses_another() {
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_common::model::IdempotencyKey;
    use golem_common::model::agent::{AgentTypeName, Snapshotting};
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::schema::SchemaValue;
    use golem_common::schema::agent::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
        OutputSchema,
    };

    let resident = ResidentWorker::start().await;
    let worker = resident.worker.clone();
    let _commands = resident.install_running().await;
    let agent_type = AgentTypeName("Counter".into());
    let metadata = ComponentMetadata::from_parts(
        Default::default(),
        Vec::new(),
        vec![AgentTypeSchema {
            type_name: agent_type.clone(),
            kind: AgentTypeKind::Regular,
            description: String::new(),
            source_language: String::new(),
            schema: golem_common::schema::SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([]),
            },
            methods: vec![AgentMethodSchema {
                name: "count".into(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([]),
                output_schema: OutputSchema::Unit,
                http_endpoint: Vec::new(),
                read_only: None,
            }],
            dependencies: Vec::new(),
            mode: AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(golem_schema::Empty {}),
            config: Vec::new(),
            a2a: None,
        }],
        Default::default(),
    );
    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0249));
    let callee = worker.owned_agent_id.agent_id;
    let fingerprint = worker.initial_worker_metadata.fingerprint;
    let start = |key: InvocationId, attempt: uuid::Uuid, stored_config: Option<Vec<u8>>| {
        let worker = worker.clone();
        let metadata = metadata.clone();
        let agent_type = agent_type.clone();
        async move {
            let request = InvocationStart {
                method_name: Some("count".into()),
                idempotency_key: Some(IdempotencyKey::from_uuid(key.0).into()),
                environment_id: Some(worker.owned_agent_id.environment_id.into()),
                attempt_id: Some(attempt.into()),
                expected_callee_fingerprint: Some(fingerprint.0.into()),
                input: Some(
                    golem_common::schema::streaming::encode_recursive_stream_value(
                        &SchemaValue::Record { fields: Vec::new() },
                        |_, _| unreachable!("the input has no stream"),
                    )
                    .unwrap(),
                ),
                ..Default::default()
            };
            let invocation = AgentInvocation::AgentMethod {
                ancestors: Default::default(),
                idempotency_key: key,
                method_name: "count".into(),
                allow_streams: true,
                input: crate::grpc::capture_method_input(&request).unwrap(),
                invocation_context:
                    golem_common::model::invocation_context::InvocationContextStack::fresh(),
                caller: golem_common::model::caller::Caller::anonymous(),
                scope_card: None,
            };
            let (committed, notified) = tokio::sync::oneshot::channel();
            let mut durable = crate::grpc::build_durable_streaming_request(
                &request,
                callee,
                Some(&agent_type),
                &metadata,
                ComponentRevision::INITIAL,
                fingerprint,
                invocation,
                0,
                committed,
                8,
            )
            .unwrap();
            if let Some(config) = stored_config {
                durable.attempt.invocation.execution_config = config;
            }
            let accepted = worker
                .accept_durable_streaming_invocation(durable)
                .await
                .map(|acceptance| (acceptance.replayed, acceptance.prepared.attempt.attempt_id));
            (accepted, notified.await.is_ok())
        }
    };
    let attempt = uuid::Uuid::new_v4();

    let (first, first_committed) = start(key, attempt, None).await;
    assert_eq!(
        first.unwrap(),
        (
            false,
            golem_common::model::durable_stream::AttemptId(attempt)
        )
    );
    assert!(first_committed);
    let tail = resident.oplog.current_oplog_index().await;

    let (again, _) = start(key, attempt, None).await;
    assert_eq!(
        again.unwrap(),
        (
            true,
            golem_common::model::durable_stream::AttemptId(attempt)
        ),
        "the same attempt reuses the prepared session"
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail);

    let (other, other_committed) = start(key, uuid::Uuid::new_v4(), None).await;
    let error = other.err();
    assert!(
        matches!(&error, Some(WorkerExecutorError::InvalidRequest { details })
            if details.starts_with("AttemptConflict:")),
        "another attempt conflicts with the prepared session: {error:?}"
    );
    assert!(!other_committed);
    assert_eq!(resident.oplog.current_oplog_index().await, tail);

    // A retry of a session whose stored execution configuration does not decode differs from it
    // only in that configuration. The stored configuration is a read error of its entry, not a
    // conflict with the request.
    let unreadable = InvocationId(uuid::Uuid::from_u128(0x1628_0249_0002));
    let attempt = uuid::Uuid::new_v4();
    let (stored, stored_committed) = start(unreadable, attempt, Some(vec![99])).await;
    assert_eq!(stored.map(|(replayed, _)| replayed).ok(), Some(false));
    assert!(stored_committed);
    let tail = resident.oplog.current_oplog_index().await;
    let (read, read_committed) = start(unreadable, attempt, None).await;
    assert!(
        matches!(&read, Err(WorkerExecutorError::OplogFailed { agent_id, failure: OplogFailure::Failed { details } })
            if *agent_id == worker.owned_agent_id.agent_id
                && details.contains("stream execution config")),
        "an undecodable stored configuration is a read error, not a conflict: {read:?}"
    );
    assert!(!read_committed);
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    resident.stop().await;
}

#[test]
#[test_r::timeout("60s")]
async fn prepared_streaming_tool_retries_must_match_the_accepted_overlay() {
    use golem_api_grpc::proto::golem::worker::InvocationStart;
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::model::tool::{ToolBindingOwner, ToolName, ToolSource};
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let _commands = resident.install_running().await;
    let key = InvocationId(uuid::Uuid::new_v4());
    let fingerprint = worker.initial_worker_metadata.fingerprint;
    let request = InvocationStart {
        environment_id: Some(worker.owned_agent_id.environment_id.into()),
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: Some(fingerprint.0.into()),
        ..Default::default()
    };
    let tool_name: ToolName = "env-probe".try_into().unwrap();
    let activation = crate::test_tools::tool_activation(
        tool_name.clone(),
        ToolSource::Component {
            component_id: Default::default(),
            component_revision: ComponentRevision::INITIAL,
            component_name: "test:tool".try_into().unwrap(),
        },
        ToolBindingOwner::AgentType {
            agent_type_name: "Counter".parse().unwrap(),
        },
        Default::default(),
    );
    let prepare = |entries: [(&str, &str); 2]| {
        let (committed, notified) = tokio::sync::oneshot::channel();
        let invocation = AgentInvocation::ExternalTool {
            idempotency_key: key,
            tool_name: tool_name.clone(),
            command_path: vec![],
            input: Box::new(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(Vec::new())),
                SchemaValue::Record { fields: Vec::new() },
            )),
            stdin: false,
            stdout: true,
            stderr: false,
            activation: Box::new(activation.clone()),
            invocation_context:
                golem_common::model::invocation_context::InvocationContextStack::fresh(),
            ancestors: Default::default(),
            caller: golem_common::model::caller::Caller::anonymous(),
            scope_card: None,
            env_overlay: entries
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        };
        let durable = crate::grpc::build_durable_streaming_request(
            &request,
            worker.owned_agent_id.agent_id,
            None,
            &ComponentMetadata::default(),
            ComponentRevision::INITIAL,
            fingerprint,
            invocation,
            0,
            committed,
            8,
        )
        .unwrap();
        (durable, notified)
    };

    // All preparations precede admission, so none can consult an existing invocation.
    let (first, first_committed) = prepare([("TERM", "xterm"), ("COLUMNS", "80")]);
    let (different, different_committed) = prepare([("TERM", "xterm"), ("COLUMNS", "132")]);
    let (reordered, _) = prepare([("COLUMNS", "80"), ("TERM", "xterm")]);
    assert!(
        !worker
            .accept_durable_streaming_invocation(first)
            .await
            .unwrap()
            .replayed
    );
    assert!(first_committed.await.is_ok());
    let tail = resident.oplog.current_oplog_index().await;

    let conflict = worker
        .accept_durable_streaming_invocation(different)
        .await
        .err();
    assert!(
        matches!(&conflict, Some(WorkerExecutorError::InvalidRequest { details })
        if details.starts_with("IdempotencyConflict:")),
        "expected an overlay conflict, got {conflict:?}"
    );
    assert!(different_committed.await.is_err());
    assert!(
        worker
            .accept_durable_streaming_invocation(reordered)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    resident.stop().await;
}
#[test]
#[test_r::timeout("60s")]
async fn a_retry_marker_cached_after_the_status_was_read_stays_pending() {
    use crate::model::LookupResult;

    let resident = ResidentWorker::start().await;
    let worker = &resident.worker;
    let key = InvocationId(uuid::Uuid::from_u128(0x1628_0404));

    let read_before_start = worker.try_get_repaired_status().await.unwrap();
    resident.record_retry(key, 0).await;

    // The concurrent lookup sees the folded marker as pending.
    assert_eq!(
        worker.try_lookup_invocation_result(&key).await.unwrap(),
        LookupResult::Pending
    );
    // The waiter's lookup, with the status it read before the start. The status has no pending
    // entry in this fixture, so `New` is allowed; the marker must never appear as a failure.
    let waiter = worker
        .lookup_invocation_result_in(read_before_start, &key)
        .await
        .unwrap();
    assert!(
        matches!(waiter, LookupResult::New | LookupResult::Pending),
        "a stale status read the retry marker as the result: {waiter:?}"
    );
    resident.stop().await;
}

#[test]
#[test_r::timeout("60s")]
async fn an_indexed_retry_marker_newer_than_the_status_stays_pending() {
    let resident = ResidentWorker::start_with(|config| {
        config.invocation_results.recent_capacity = 1;
        config.invocation_results.bloom_bits = 128;
        config.invocation_results.bloom_hashes = 3;
    })
    .await;
    let worker = &resident.worker;
    for n in 1..=3 {
        resident
            .oplog
            .add(OplogEntry::CancelPendingInvocation {
                timestamp: Timestamp::now_utc(),
                invocation_id: InvocationId(uuid::Uuid::from_u128(n)),
                requester: None,
                removal_reason: None,
            })
            .await
            .unwrap();
    }
    worker
        .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
        .await
        .unwrap();
    let read_before_start = worker.try_get_repaired_status().await.unwrap();
    assert!(!read_before_start.invocation_results.is_exact_complete());
    let key = (1000..100_000)
        .map(|n| InvocationId(uuid::Uuid::from_u128(n)))
        .find(|key| read_before_start.invocation_results.might_contain(key))
        .expect("an absent key that the Bloom filter does not rule out");
    assert!(
        read_before_start
            .invocation_results
            .position(&key)
            .is_none()
    );

    resident.record_retry(key, 0).await;
    let current = worker.try_get_repaired_status().await.unwrap();
    worker
        .deps
        .worker_service()
        .catch_up_invocation_result_index(
            &worker.owned_agent_id,
            worker.agent_mode(),
            worker.initial_worker_metadata.fingerprint,
            &current,
        )
        .await
        .unwrap();
    assert_eq!(
        worker
            .lookup_invocation_result_in(read_before_start, &key)
            .await
            .unwrap(),
        LookupResult::Pending,
        "the persisted index can be newer than the waiter's status"
    );
    resident.stop().await;
}

#[test]
#[test_r::timeout("60s")]
async fn stopping_a_retrying_invocation_notifies_waiters_and_allows_a_later_success() {
    for actor_loss_cleanup in [false, true] {
        let resident = ResidentWorker::start().await;
        let worker = &resident.worker;
        let key = InvocationId(uuid::Uuid::from_u128(0x1628_0405));
        resident.record_retry(key, 0).await;
        assert_eq!(
            worker.try_lookup_invocation_result(&key).await.unwrap(),
            LookupResult::Pending
        );
        let subscription = worker.events().subscribe();
        let stop_error = WorkerExecutorError::runtime("retry stopped");
        worker
            .fail_pending_invocations_for_stop(stop_error.clone(), actor_loss_cleanup)
            .await;
        assert_eq!(
            within_five_seconds(
                "stop must notify the retrying invocation's waiter",
                worker.wait_for_invocation_result(&key, subscription)
            )
            .await
            .unwrap(),
            LookupResult::Complete(Err(stop_error)),
            "actor_loss_cleanup={actor_loss_cleanup}"
        );

        worker.store_invocation_resuming(&key).await;
        assert_eq!(
            worker.try_lookup_invocation_result(&key).await.unwrap(),
            LookupResult::Pending
        );
        let output = cached_output(37);
        let finished = resident
            .oplog
            .add(OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id: key,
                result: golem_common::model::oplog::FinishedResult::Payload(
                    OplogPayload::SerializedInline {
                        bytes: golem_common::serialization::serialize(&output.result).unwrap(),
                        cached: None,
                    },
                ),
                method_name: Some("count".into()),
                consumed_fuel: 0,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement: false,
            })
            .await
            .unwrap();
        worker
            .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
            .await
            .unwrap();
        worker
            .store_invocation_success(
                &key,
                AgentInvocationOutput {
                    oplog_index: Some(finished),
                    ..output.clone()
                },
            )
            .await;
        assert!(
            matches!(worker.try_lookup_invocation_result(&key).await.unwrap(),
                LookupResult::Complete(Ok(actual)) if actual.result == output.result)
        );
        resident.stop().await;
    }
}

#[test]
#[test_r::timeout("60s")]
async fn pending_retry_lookups_do_not_read_error_history() {
    for history_entries in [64, 8192] {
        let resident = ResidentWorker::start().await;
        let worker = &resident.worker;
        let key = InvocationId(uuid::Uuid::from_u128(0x1628_0406));
        let start = resident.record_retry(key, history_entries).await;
        resident.indexed.reset();
        for _ in 0..10 {
            assert_eq!(
                worker.try_lookup_invocation_result(&key).await.unwrap(),
                LookupResult::Pending
            );
        }
        let reads = resident.indexed.reads();
        assert_eq!(reads, 0, "history_entries={history_entries}");

        resident
            .oplog
            .add(OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(key),
                AgentError::TransientError("retry exhausted".to_string()),
                start,
                Some(golem_common::model::retry_policy::RetryPolicyState::Terminal),
                None,
                None,
            ))
            .await
            .unwrap();
        worker
            .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
            .await
            .unwrap();
        assert!(matches!(
            worker.try_lookup_invocation_result(&key).await.unwrap(),
            LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed {
                error: AgentError::TransientError(message), ..
            })) if message == "retry exhausted"
        ));
        resident.stop().await;
    }
}

impl ResidentWorker {
    /// Records the start of the invocation `key`, a suspension after it and, when `cancelled`, a
    /// cancel request that the suspended agent has not delivered.
    async fn record_suspended_invocation(&self, key: InvocationId, cancelled: bool) {
        let mut started = crate::services::oplog::retention::test_oplog::invocation_started();
        let OplogEntry::AgentInvocationStarted { invocation_id, .. } = &mut started else {
            unreachable!()
        };
        *invocation_id = key;
        self.oplog.add(started).await.unwrap();
        self.oplog.add(OplogEntry::suspend()).await.unwrap();
        if cancelled {
            self.oplog
                .add(OplogEntry::invocation_cancel_requested(key, None))
                .await
                .unwrap();
        }
        self.worker
            .commit_oplog_and_update_state(crate::services::oplog::CommitLevel::Always)
            .await
            .unwrap();
    }

    /// The binding of an awaited call that another agent sent to this worker.
    fn awaited_rpc_binding(&self) -> Box<golem_common::model::oplog::AwaitedRpcBinding> {
        use golem_common::model::oplog::{AwaitedRpcBinding, AwaitedRpcSource};
        use golem_common::model::{AgentId, IdempotencyKey, InvocationRequestKey};
        let OplogEntry::AgentInvocationStarted { payload, .. } =
            crate::services::oplog::retention::test_oplog::invocation_started()
        else {
            unreachable!()
        };
        let OplogPayload::Inline(payload) = payload else {
            unreachable!()
        };
        let target = self.worker.owned_agent_id.clone();
        Box::new(AwaitedRpcBinding {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(target.environment_id, &AgentId::from_parts(72, 3)),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                start_index: OplogIndex::from_u64(5),
            },
            target,
            target_fingerprint: self.worker.initial_worker_metadata.fingerprint,
            request_key: InvocationRequestKey::Internal(IdempotencyKey::fresh()),
            method_name: "read".into(),
            payload: *payload,
            source_request_digest: [31; 32],
            logical_streaming_origin: None,
        })
    }
}

/// Calls `request` while the instance is locked, retires the generation as a revert does and then
/// releases the lock. Nothing starts a retired generation, so the request must fail and record
/// nothing: its caller repeats it on the next generation.
async fn assert_a_retired_generation_refuses<T: std::fmt::Debug>(
    request: impl AsyncFnOnce(&ResidentWorker, InvocationId) -> Result<T, WorkerExecutorError>,
) {
    let resident = ResidentWorker::start().await;
    let key = InvocationId(uuid::Uuid::from_u128(0x1061));
    resident.record_suspended_invocation(key, false).await;
    let tail = resident.oplog.current_oplog_index().await;
    let lifecycle = resident.worker.instance.lock().await;
    let (answer, ()) = tokio::join!(request(&resident, key), async {
        resident.worker.owner_retirement_requested.cancel();
        drop(lifecycle);
    });
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!(resident.oplog.current_oplog_index().await, tail);
    resident.stop().await;
}

#[test]
#[test_r::timeout("60s")]
async fn a_cancel_that_waited_for_a_retiring_generation_records_no_request() {
    assert_a_retired_generation_refuses(async |resident, key| {
        resident.worker.cancel_invocation(key, None).await
    })
    .await;
}

#[test]
#[test_r::timeout("60s")]
async fn an_awaited_rpc_cancel_that_waited_for_a_retiring_generation_records_no_answer() {
    assert_a_retired_generation_refuses(async |resident, _| {
        let binding = resident.awaited_rpc_binding();
        resident
            .worker
            .cancel_awaited_rpc(crate::services::rpc::awaited_rpc::VerifiedDroppedRpc { binding })
            .await
    })
    .await;
}

#[test]
#[test_r::timeout("60s")]
async fn an_awaited_rpc_reservation_that_waited_for_a_retiring_generation_is_not_made() {
    assert_a_retired_generation_refuses(async |resident, _| {
        let binding = resident.awaited_rpc_binding();
        resident.worker.reserve_awaited_rpc(binding).await
    })
    .await;
}

/// The cancel request was committed, and the revert retired the generation before the start that
/// the request asked for. The revert then rejects its cut, so nothing else starts the agent.
#[test]
#[test_r::timeout("60s")]
async fn a_rejected_revert_starts_an_agent_that_holds_an_undelivered_cancel_request() {
    let resident = ResidentWorker::start().await;
    let key = InvocationId(uuid::Uuid::from_u128(0x1061));
    resident.record_suspended_invocation(key, true).await;
    let deps = &resident.worker.deps;
    let id = &resident.worker.owned_agent_id;
    let reverted = deps.active_agents().get_existing(deps, id).await.unwrap();
    let after_the_tail = OplogIndex::from_u64(1_000);
    let result = reverted
        .revert_to_last_oplog_index(after_the_tail, None, crate::test_callers::sample_caller())
        .await;
    assert!(
        matches!(result, Err(WorkerExecutorError::InvalidRequest { .. })),
        "{result:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while deps.active_agents().try_get(id).await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the revert must start the generation that replaces the one it retired");
    resident.stop().await;
}
