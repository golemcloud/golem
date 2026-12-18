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

//! The creation record that an invocation's owner supplies at its acceptance: the entry that
//! accepts the invocation stores it, and the lookup returns it without starting the agent.

use crate::Tracing;
use crate::active_agents::{ComponentLoadGate, GatedComponentService};
use crate::webhooks_and_promises::{PayloadBlobs, external_payloads};
use golem_common::base_model::InvocationCreationRecord;
use golem_common::base_model::durable_stream::{
    AttachmentId, AttemptId, DURABLE_STREAM_FORMAT_VERSION, MAX_DURABLE_STREAMS_PER_SESSION,
    PersistedInvocationTarget, PersistedStreamInvocationDescriptor, SessionStreamRole,
    StartAttemptDescriptor, StreamInvocationId, StreamRegistrationCoordinate,
    StreamRegistrationInvocation, StreamRootKind, StreamSessionExpiryPolicy, StreamSessionMapping,
    StreamSourceKind,
};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::{ComponentDto, ComponentRevision};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_common::model::{
    AgentFingerprint, AgentInvocation, IdempotencyKey, InvocationId, InvocationRequestKey,
    OwnedAgentId, PromiseId,
};
use golem_common::schema::{SchemaGraph, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::schema::SchemaFingerprintV1;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::durable_host::durable_stream::ProducerRegistrationRequest;
use golem_worker_executor::worker::DurableStreamingInvocationRequest;
use golem_worker_executor_test_utils::creation_records::{CreationRecordSupplier, REFUSAL};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, callers, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// How long a test waits between two reads of the oplog.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The invocation ID that the request with `key` for `method` of `agent` gets.
async fn invocation_id(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    key: &IdempotencyKey,
    method: &str,
) -> anyhow::Result<InvocationId> {
    executor
        .finalized_invocation_key(
            &agent.agent_id,
            &InvocationRequestKey::external(executor.idempotency_scope(), Some(key)),
            method,
        )
        .await
}

/// The creation records in the acceptance entries of the invocation `id`, one per entry.
async fn stored_records(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    id: InvocationId,
) -> Vec<Option<InvocationCreationRecord>> {
    executor
        .stored_oplog(&agent.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                creation_record,
                ..
            } if invocation_id == id => Some(creation_record.map(|record| *record)),
            _ => None,
        })
        .collect()
}

/// One agent has a finished, a running and a pending invocation. Each keeps the record that its
/// acceptance stored, also when its request is repeated, and also after a restart, where the
/// lookup answers before the agent's component is loaded.
#[test]
#[timeout("4m")]
async fn pending_running_and_finished_invocations_keep_their_creation_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let supplier = Arc::new(CreationRecordSupplier::default());
    let component_load = Arc::new(ComponentLoadGate::new());
    let gate = component_load.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(GatedComponentService {
                    inner,
                    gate: gate.clone(),
                })
            })),
            ..Default::default()
        }
        .with_creation_records(&supplier),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_key = agent_key!("GolemHostApi", "creation-records");
    let agent = executor
        .start_agent(&component.id, agent_key.clone())
        .await?;

    let finished_key = IdempotencyKey::fresh();
    let release = executor
        .invoke_and_await_typed_with_key::<PromiseId>(
            &component,
            &agent_key,
            &finished_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    let running_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &running_key,
            "await_promise",
            data_value!(release.clone()),
        )
        .await?;
    let pending_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;

    let finished = invocation_id(&executor, &agent, &finished_key, "create_promise").await?;
    let running = invocation_id(&executor, &agent, &running_key, "await_promise").await?;
    let pending = invocation_id(&executor, &agent, &pending_key, "create_promise").await?;
    let unknown = invocation_id(
        &executor,
        &agent,
        &IdempotencyKey::fresh(),
        "create_promise",
    )
    .await?;
    poll_until(
        SETTLE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "the start of the invocation that awaits the promise",
        || async {
            let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
            Ok(if oplog.invocation(&running).started.is_empty() {
                Err("it is pending".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    // The hook ran once for each invocation and the acceptance entry stores what it supplied.
    let mut records = Vec::new();
    for id in [finished, running, pending] {
        let supplied = supplier.supplied_for(&id);
        assert_eq!(supplied.len(), 1, "one hook run for {id}");
        let record = supplied.into_iter().next();
        assert_eq!(
            stored_records(&executor, &agent, id).await,
            std::slice::from_ref(&record)
        );
        assert_eq!(
            executor.invocation_creation_record(&agent, &id).await?,
            record
        );
        records.push((id, record));
    }
    assert_eq!(
        executor
            .invocation_creation_record(&agent, &unknown)
            .await?,
        None
    );

    // A repeated request finds the accepted invocation.
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_key,
            &finished_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &running_key,
            "await_promise",
            data_value!(release.clone()),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    for (id, record) in &records {
        assert_eq!(supplier.supplied_for(id).len(), 1, "no second run for {id}");
        assert_eq!(
            stored_records(&executor, &agent, *id).await,
            std::slice::from_ref(record)
        );
    }

    // The recovery of the agent waits in the load of its component, so no replayed host call ran.
    component_load.arm();
    let executor = executor.restart(Teardown::Drop).await?;
    within(
        GATE_TIMEOUT,
        "the recovery to load the component",
        component_load.entered(),
    )
    .await?;
    for (id, record) in &records {
        assert_eq!(
            &executor.invocation_creation_record(&agent, id).await?,
            record
        );
    }
    assert_eq!(
        executor
            .invocation_creation_record(&agent, &unknown)
            .await?,
        None
    );
    assert_eq!(
        executor.instance_load_count(&agent.agent_id),
        0,
        "the lookups must not start the agent"
    );
    component_load.release();

    executor
        .complete_promise(&context.default_environment_id, &release, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_key,
            &pending_key,
            "create_promise",
            data_value!(),
        )
        .await?;
    for (id, record) in &records {
        assert_eq!(
            supplier.supplied_for(id).len(),
            1,
            "recovery must not run the hook again for {id}"
        );
        assert_eq!(
            &executor.invocation_creation_record(&agent, id).await?,
            record
        );
    }
    Ok(())
}

/// An idle agent whose oplog payloads are all in blob storage, and the owner of the creation
/// records of its invocations.
struct ExternalPayloadAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_key: ParsedAgentKey,
    agent: OwnedAgentId,
    blobs: Arc<PayloadBlobs>,
    supplier: Arc<CreationRecordSupplier>,
}

impl ExternalPayloadAgent {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let blobs = Arc::new(PayloadBlobs::default());
        let supplier = Arc::new(CreationRecordSupplier::default());
        let executor = start_with_overrides(
            deps,
            &context,
            external_payloads(&blobs).with_creation_records(&supplier),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let agent_key = agent_key!("GolemHostApi", "refused-acceptance");
        let agent = executor
            .start_agent(&component.id, agent_key.clone())
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent_key, "create_promise", data_value!())
            .await?;
        Ok(Self {
            executor,
            component,
            agent_key,
            agent,
            blobs,
            supplier,
        })
    }

    /// The uploads since the first `before` ones, each with whether its blob is still stored.
    fn uploads_after(&self, before: usize) -> Vec<bool> {
        let stored = self.blobs.stored(&self.agent.agent_id);
        self.blobs
            .uploads(&self.agent.agent_id)
            .iter()
            .skip(before)
            .map(|path| stored.contains(path))
            .collect()
    }

    fn upload_count(&self) -> usize {
        self.blobs.uploads(&self.agent.agent_id).len()
    }

    /// Asserts that the invocation `id` was accepted once, with the one record its owner supplied.
    async fn assert_accepted_once(&self, id: InvocationId) {
        let supplied = self.supplier.supplied_for(&id);
        assert_eq!(supplied.len(), 1, "one hook run for {id}");
        assert_eq!(
            stored_records(&self.executor, &self.agent, id).await,
            [supplied.into_iter().next()]
        );
    }
}

/// An owner that refuses an invocation leaves neither its pending entry nor its uploaded request.
#[test]
#[timeout("2m")]
async fn a_refused_invocation_leaves_no_entry_and_no_payload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ExternalPayloadAgent::start(last_unique_id, deps, host_api_tests).await?;
    let key = IdempotencyKey::fresh();
    let id = invocation_id(&fixture.executor, &fixture.agent, &key, "create_promise").await?;

    fixture.supplier.refuse_invocations(true);
    let uploads = fixture.upload_count();
    let error = fixture
        .executor
        .invoke_agent_with_key(
            &fixture.component,
            &fixture.agent_key,
            &key,
            "create_promise",
            data_value!(),
        )
        .await
        .unwrap_err();
    assert_worker_error!(
        error,
        WorkerExecutorError::InvalidRequest { details } if details == REFUSAL
    );
    assert_eq!(
        stored_records(&fixture.executor, &fixture.agent, id).await,
        []
    );
    assert_eq!(
        fixture.uploads_after(uploads),
        [false],
        "the request is uploaded once, and deleted with the refusal"
    );

    fixture.supplier.refuse_invocations(false);
    fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.component,
            &fixture.agent_key,
            &key,
            "create_promise",
            data_value!(),
        )
        .await?;
    fixture.assert_accepted_once(id).await;
    Ok(())
}

/// The start of the streaming invocation `id` of `create_promise`, whose input has
/// `input_streams` streams with the same coordinate. The method has no such input, but the durable
/// acceptance does not compare the streams with the method.
fn streaming_invocation(
    agent: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    id: InvocationId,
    input_streams: usize,
) -> DurableStreamingInvocationRequest {
    let session_key = StreamInvocationId {
        callee_environment_id: agent.environment_id,
        callee: agent.agent_id,
        callee_fingerprint: fingerprint,
        idempotency_key: id,
    };
    let attachment_id = AttachmentId::primary(agent.environment_id, &agent.agent_id, &id).unwrap();
    let registration = ProducerRegistrationRequest {
        entity_parent_start_index: None,
        coordinate: StreamRegistrationCoordinate::Root {
            invocation_id: session_key.clone(),
            root_kind: StreamRootKind::MethodInput,
            recursive_value_path: Vec::new(),
        },
        source_kind: StreamSourceKind::ExternalInlineInput,
        source_invocation: StreamRegistrationInvocation::Local(id),
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        session_mapping: Some(StreamSessionMapping {
            session_key: session_key.clone(),
            attachment_id,
            role: SessionStreamRole::Input,
        }),
    };
    let input = SchemaValue::Record { fields: Vec::new() };
    DurableStreamingInvocationRequest {
        attempt: StartAttemptDescriptor {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: session_key.clone(),
            attachment_id,
            expected_callee_fingerprint: fingerprint,
            attempt_id: AttemptId(uuid::Uuid::new_v4()),
            invocation: PersistedStreamInvocationDescriptor {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key,
                target_component_revision: ComponentRevision::INITIAL,
                target: PersistedInvocationTarget::AgentMethod {
                    method_name: "create_promise".to_string(),
                },
                invocation_value: Vec::new(),
                stream_handles: Vec::new(),
                execution_config: Vec::new(),
                effective_identity: Vec::new(),
            },
            effective_identity: Vec::new(),
            live_join_buffer_events: 8,
        },
        public_session_id: id.to_string(),
        expiry_policy: StreamSessionExpiryPolicy::None,
        expiry_deadline_millis: None,
        registrations: (0..input_streams as u64)
            .map(|transport_id| (transport_id, registration.clone()))
            .collect(),
        foreign_mappings: Vec::new(),
        input_schema: Arc::new(SchemaGraph::empty()),
        input_element_types: Vec::new(),
        invocation: AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: id,
            method_name: "create_promise".to_string(),
            allow_streams: true,
            input: input.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: callers::anonymous(),
            scope_card: None,
            authority: None,
            parent_invocation: None,
        },
        acceptance_committed: tokio::sync::oneshot::channel().0,
    }
}

/// A streaming invocation whose preparation fails was never accepted, so its owner does not learn
/// of it. A valid retry is accepted once.
#[test]
#[timeout("2m")]
async fn a_streaming_invocation_with_too_many_streams_does_not_reach_its_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ExternalPayloadAgent::start(last_unique_id, deps, host_api_tests).await?;
    let fingerprint = fixture
        .executor
        .agent_fingerprint(&fixture.agent.agent_id)
        .await?;
    let id = InvocationId::new();
    let start = |input_streams| {
        fixture.executor.accept_durable_streaming_invocation(
            &fixture.agent,
            streaming_invocation(&fixture.agent, fingerprint, id, input_streams),
        )
    };

    let error = start(MAX_DURABLE_STREAMS_PER_SESSION + 1)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("StreamLimit"),
        "the preparation counts the streams of the session: {error}"
    );
    assert_eq!(fixture.supplier.supplied_for(&id), []);
    assert_eq!(
        stored_records(&fixture.executor, &fixture.agent, id).await,
        []
    );

    start(0).await?;
    fixture.assert_accepted_once(id).await;
    Ok(())
}

/// A streaming invocation whose session record is malformed was never accepted, so its owner does
/// not learn of it. The malformed part here is the empty public session ID, of an invocation whose
/// input stream is registered with it.
#[test]
#[timeout("2m")]
async fn a_malformed_streaming_invocation_does_not_reach_its_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ExternalPayloadAgent::start(last_unique_id, deps, host_api_tests).await?;
    let fingerprint = fixture
        .executor
        .agent_fingerprint(&fixture.agent.agent_id)
        .await?;
    let id = InvocationId::new();

    let mut malformed = streaming_invocation(&fixture.agent, fingerprint, id, 1);
    malformed.public_session_id = String::new();
    fixture
        .executor
        .accept_durable_streaming_invocation(&fixture.agent, malformed)
        .await
        .unwrap_err();
    assert_eq!(fixture.supplier.supplied_for(&id), []);
    assert_eq!(
        stored_records(&fixture.executor, &fixture.agent, id).await,
        []
    );

    let valid = streaming_invocation(&fixture.agent, fingerprint, id, 1);
    fixture
        .executor
        .accept_durable_streaming_invocation(&fixture.agent, valid)
        .await?;
    fixture.assert_accepted_once(id).await;
    Ok(())
}

/// Two streams of one request with the same coordinate cannot both be registered, so the request
/// was never accepted and its owner does not learn of it. A valid retry is accepted once.
#[test]
#[timeout("2m")]
async fn a_streaming_invocation_with_a_repeated_coordinate_does_not_reach_its_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ExternalPayloadAgent::start(last_unique_id, deps, host_api_tests).await?;
    let fingerprint = fixture
        .executor
        .agent_fingerprint(&fixture.agent.agent_id)
        .await?;
    let id = InvocationId::new();
    let start = |input_streams| {
        fixture.executor.accept_durable_streaming_invocation(
            &fixture.agent,
            streaming_invocation(&fixture.agent, fingerprint, id, input_streams),
        )
    };

    let error = start(2).await.unwrap_err();
    assert!(
        error.to_string().contains("RegistrationDivergence"),
        "the preparation compares the coordinates of the streams: {error}"
    );
    assert_eq!(fixture.supplier.supplied_for(&id), []);
    assert_eq!(
        stored_records(&fixture.executor, &fixture.agent, id).await,
        []
    );

    start(1).await?;
    fixture.assert_accepted_once(id).await;
    Ok(())
}

/// An owner that refuses a streaming invocation leaves neither its pending entry nor its uploaded
/// request, and the agent accepts the next start of the session.
#[test]
#[timeout("2m")]
async fn a_refused_streaming_invocation_leaves_no_entry_and_no_payload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = ExternalPayloadAgent::start(last_unique_id, deps, host_api_tests).await?;
    let fingerprint = fixture
        .executor
        .agent_fingerprint(&fixture.agent.agent_id)
        .await?;
    let id = InvocationId::new();
    let start = || {
        fixture.executor.accept_durable_streaming_invocation(
            &fixture.agent,
            streaming_invocation(&fixture.agent, fingerprint, id, 0),
        )
    };

    fixture.supplier.refuse_invocations(true);
    let uploads = fixture.upload_count();
    assert_eq!(
        start().await,
        Err(WorkerExecutorError::invalid_request(REFUSAL))
    );
    assert_eq!(
        stored_records(&fixture.executor, &fixture.agent, id).await,
        []
    );
    assert_eq!(
        fixture.uploads_after(uploads),
        [false],
        "the request is uploaded once, and deleted with the refusal"
    );

    fixture.supplier.refuse_invocations(false);
    start().await?;
    fixture.assert_accepted_once(id).await;
    Ok(())
}
