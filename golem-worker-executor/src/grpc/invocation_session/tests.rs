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

use super::*;
use crate::durable_host::durable_stream::tests::TestOplog;
use crate::services::oplog::{OplogReadError, UnreadableOplog};
use golem_common::base_model::durable_stream::StreamError;
use golem_common::model::AgentId;
use golem_common::model::durable_stream::SessionFailure;
use golem_common::model::oplog::OplogIndex;
use test_r::test;

struct TestConsumerJournal(Arc<TestOplog>);

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl crate::durable_host::durable_session::DurableStreamConsumerJournal for TestConsumerJournal {
    async fn commit(&self) -> Result<(), SessionError> {
        use crate::services::oplog::{CommitLevel, Oplog};
        self.0.commit(CommitLevel::Always).await.unwrap();
        Ok(())
    }

    async fn committed_finished_index(
        &self,
        _session: &golem_common::model::durable_stream::StreamSessionKey,
    ) -> Result<Option<OplogIndex>, SessionError> {
        Ok(None)
    }
}

fn unreadable() -> UnreadableOplog {
    UnreadableOplog {
        agent_id: AgentId::from_parts(7, 1),
        error: OplogReadError::Gap {
            start: OplogIndex::INITIAL,
            end: OplogIndex::from_u64(2),
        },
    }
}

#[test]
async fn detached_tool_trigger_stdin_requires_executor_origin_and_one_foreign_input() {
    use golem_api_grpc::proto::golem::worker::{
        AgentInvocationMode, ExternalToolInvocation, InvocationContext, StreamInvocationIdentity,
    };
    use golem_common::model::caller::{AgentPrincipal, Caller, Principal};
    use golem_common::model::durable_stream::StreamSessionMappingRecord;

    let (_, _, handle) = routed_stream_session(SessionStreamRole::Input).await;
    let origin = &handle.source_invocation;
    let request = InvocationStart {
        mode: AgentInvocationMode::Schedule as i32,
        requires_own_record: true,
        external_tool: Some(ExternalToolInvocation {
            stdin: true,
            ..Default::default()
        }),
        origin_invocation: Some(StreamInvocationIdentity {
            callee_environment_id: Some(origin.callee_environment_id.into()),
            callee: Some(origin.callee.into()),
            callee_fingerprint: Some(origin.callee_fingerprint.0.into()),
            idempotency_key: Some(origin.idempotency_key.into()),
        }),
        context: Some(InvocationContext {
            parent: Some(handle.producer.into()),
            ..Default::default()
        }),
        caller: Some(
            Caller::entry(Principal::Agent(AgentPrincipal::of_agent(
                "https://issuer.example".into(),
                handle.producer,
                handle.expected_producer_fingerprint,
                golem_common::model::agent::AgentTypeName("InputSource".into()),
                handle.producer_environment_id,
            )))
            .into(),
        ),
        durable_input_mappings: vec![durable_stream_mapping_to_proto(
            &StreamSessionMappingRecord {
                transport_stream_id: 0,
                handle: handle.clone(),
                role: SessionStreamRole::ToolStdin,
            },
            None,
        )],
        ..Default::default()
    };
    request::validate_trigger_input(&request).unwrap();
    let changes: &[fn(&mut InvocationStart)] = &[
        |request| request.origin_invocation = None,
        |request| request.caller = Some(Caller::anonymous().into()),
        |request| {
            request.schedule_at = Some(prost_types::Timestamp {
                seconds: 17,
                nanos: 3,
            })
        },
        |request| request.external_tool.as_mut().unwrap().stdout = true,
        |request| request.external_tool.as_mut().unwrap().stdin = false,
        |request| request.requires_own_record = false,
        |request| request.durable_input_mappings.clear(),
        |request| {
            request
                .durable_input_mappings
                .push(request.durable_input_mappings[0].clone())
        },
        |request| {
            request.durable_input_mappings[0]
                .handle
                .as_mut()
                .unwrap()
                .producer = Some(AgentId::from_parts(7, 99).into())
        },
    ];
    for change in changes {
        let mut invalid = request.clone();
        change(&mut invalid);
        assert!(request::validate_trigger_input(&invalid).is_err());
    }
}

async fn routed_stream_session(
    role: SessionStreamRole,
) -> (
    StreamSession,
    Arc<tokio::sync::Mutex<InvocationSessionState>>,
    golem_common::model::durable_stream::DurableStreamHandle,
) {
    routed_stream_session_on(Arc::new(TestOplog::default()), role).await
}

/// A stream session attached at epoch 1 with one mapped stream of `role`, kept in `oplog`.
async fn routed_stream_session_on(
    oplog: Arc<TestOplog>,
    role: SessionStreamRole,
) -> (
    StreamSession,
    Arc<tokio::sync::Mutex<InvocationSessionState>>,
    golem_common::model::durable_stream::DurableStreamHandle,
) {
    use crate::durable_host::durable_stream::DurableStreamStore;
    use crate::durable_host::durable_stream::tests::{identity, registration};
    use crate::services::oplog::Oplog;
    use golem_common::model::durable_stream::{
        StreamSessionAttachedRecord, StreamSessionExpiryPolicy, StreamSessionMappingRecord,
        StreamSessionPreparedRecord, StreamSessionRecord,
    };
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::{OplogEntry, payload::OplogPayload};

    let identity = identity();
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    let attachment_id = AttachmentId::primary(
        identity.environment_id,
        &identity.agent_id,
        &identity.invocation.idempotency_key,
    )
    .unwrap();
    let attempt_id = AttemptId::fresh();
    let mut registration = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: if role == SessionStreamRole::Input {
                StreamRootKind::MethodInput
            } else {
                StreamRootKind::MethodResult
            },
            recursive_value_path: Vec::new(),
        },
        if role == SessionStreamRole::Input {
            StreamSourceKind::ExternalInlineInput
        } else {
            StreamSourceKind::InvocationOutput
        },
    );
    registration.session_mapping = Some(StreamSessionMapping {
        session_key: identity.invocation.clone(),
        attachment_id,
        role,
    });
    let handle = producer.register(None, registration).await.unwrap().value;
    let mapping = StreamSessionMappingRecord {
        transport_stream_id: 7,
        handle: handle.clone(),
        role,
    };
    let binding = producer.local_binding(7, &handle, role).await.unwrap();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                public_session_id: identity.invocation.idempotency_key.to_string(),
                route_scope: None,
                session_key: identity.invocation.idempotency_key,
                expiry_policy: StreamSessionExpiryPolicy::None,
                expiry_deadline_millis: None,
                attempt: StartAttemptDescriptor {
                    format_version: DURABLE_STREAM_FORMAT_VERSION,
                    session_key: identity.invocation.clone(),
                    attachment_id,
                    expected_callee_fingerprint: identity.fingerprint,
                    attempt_id,
                    invocation: PersistedStreamInvocationDescriptor {
                        format_version: DURABLE_STREAM_FORMAT_VERSION,
                        session_key: identity.invocation.clone(),
                        target_component_revision: ComponentRevision::INITIAL,
                        target: PersistedInvocationTarget::AgentMethod {
                            method_name: "run".into(),
                        },
                        invocation_value: vec![1],
                        stream_handles: if role.direction() == SessionStreamRole::Input {
                            vec![handle.clone()]
                        } else {
                            Vec::new()
                        },
                        execution_config: vec![],
                        effective_identity: vec![],
                    },
                    effective_identity: vec![],
                    live_join_buffer_events: 8,
                },
                stream_mappings: vec![binding.clone()],
            }),
        )
        .await
        .unwrap();
    let pending_invocation_oplog_index = oplog
        .add(OplogEntry::pending_agent_invocation(
            None,
            identity.invocation.idempotency_key,
            Box::new(golem_common::model::InvocationRequestOperation::SaveSnapshot),
            OplogPayload::Inline(Box::new(
                golem_common::model::StoredAgentInvocationPayload::SaveSnapshot {
                    caller: golem_common::model::caller::Caller::anonymous(),
                },
            )),
            TraceId::generate(),
            vec![],
            vec![],
            Default::default(),
            true,
            None,
        ))
        .await
        .unwrap();
    producer
        .append_session_record(
            None,
            StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.idempotency_key,
                acceptance: oplog.session_acceptance(&identity.invocation.idempotency_key),
                attachment_id,
                attempt_id,
                epoch: 1,
                pending_invocation_oplog_index,
            }),
        )
        .await
        .unwrap();
    let streams = StreamSession::open(
        producer,
        oplog.clone(),
        StreamRegistrationInvocation::Remote(identity.invocation.clone()),
        [binding],
    )
    .await
    .unwrap()
    .with_consumer_journal(Arc::new(TestConsumerJournal(oplog)))
    .with_attachment(1, attempt_id);
    let mut state = InvocationSessionState::default();
    let input = if role == SessionStreamRole::Input {
        golem_schema::proto::golem::schema::SchemaValue {
            value: Some(
                golem_schema::proto::golem::schema::schema_value::Value::StreamReference(
                    golem_schema::proto::golem::schema::SchemaValueStreamReference { stream_id: 7 },
                ),
            ),
        }
    } else {
        golem_schema::proto::golem::schema::SchemaValue::try_from(SchemaValue::Tuple {
            elements: vec![],
        })
        .unwrap()
    };
    state
        .validate_trusted_request(&InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                method_name: Some("run".into()),
                input: Some(input),
                idempotency_key: Some(
                    golem_common::model::IdempotencyKey::new("routed-stream-session".into()).into(),
                ),
                ..Default::default()
            })),
        })
        .unwrap();
    state
        .validate_response(&InvocationResponse {
            response: Some(invocation_response::Response::Accepted(
                InvocationAccepted {
                    agent_id: Some(identity.agent_id.into()),
                    idempotency_key: Some(identity.invocation.idempotency_key.into()),
                    component_revision: Some(ComponentRevision::INITIAL.get()),
                    attachment_id: Some(attachment_id.0.into()),
                    attempt_id: Some(attempt_id.0.into()),
                    epoch: 1,
                    environment_id: Some(identity.environment_id.into()),
                    callee_fingerprint: Some(identity.fingerprint.0.into()),
                    stream_mappings: vec![durable_stream_mapping_to_proto(&mapping, None)],
                    ..Default::default()
                },
            )),
        })
        .unwrap();
    (streams, Arc::new(tokio::sync::Mutex::new(state)), handle)
}

#[test]
#[test_r::timeout("30s")]
async fn explicit_input_failure_records_the_exact_source_terminal_and_ack() {
    use crate::durable_host::durable_stream::CommittedProducerStreamEventPayload;
    use golem_api_grpc::proto::golem::worker::{
        InputStreamItem, StreamDirection, StreamEnd, input_stream_item::Payload,
    };
    use golem_common::model::durable_stream::StreamTerminalOrigin;
    use golem_schema::schema::IntoTypedSchemaValue;

    for terminal in [
        StreamTerminal::Finished,
        StreamTerminal::Failed(StreamError::Failed(
            (73u32, "input rejected".to_string())
                .into_typed_schema_value()
                .unwrap()
                .into(),
        )),
        StreamTerminal::Failed(StreamError::Interrupted("writer stopped".into())),
        StreamTerminal::Failed(StreamError::Trapped("trap".into())),
        StreamTerminal::Failed(StreamError::Abandoned),
        StreamTerminal::Failed(StreamError::ResourceExhausted("memory".into())),
    ] {
        for author in [
            StreamTerminalAuthor::Guest,
            StreamTerminalAuthor::Host,
            StreamTerminalAuthor::Protocol,
        ] {
            let (streams, state, handle) = routed_stream_session(SessionStreamRole::Input).await;
            let (responses, mut received) = InvocationSessionSender::channel(2);
            request::route_durable_request(
                &streams,
                &responses,
                &state,
                InvocationRequest {
                    request: Some(invocation_request::Request::InputItem(InputStreamItem {
                        transport_stream_id: 7,
                        sequence: 0,
                        durable_stream_id: Some(handle.stream_id.0.into()),
                        epoch: 1,
                        payload: Some(Payload::PackedU8(vec![17, 255])),
                    })),
                },
            )
            .await
            .unwrap();
            state
                .lock()
                .await
                .validate_response(&received.recv().await.unwrap().unwrap())
                .unwrap();
            let request = InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 7,
                    producer_sequence: 2,
                    durable_stream_id: Some(handle.stream_id.0.into()),
                    epoch: 1,
                    direction: StreamDirection::Input as i32,
                    authored_by: golem_api_grpc::proto::golem::worker::StreamTerminalAuthor::from(
                        author,
                    ) as i32,
                    outcome: Some(terminal.clone().try_into().unwrap()),
                    ..Default::default()
                })),
            };
            let request = InvocationRequest::decode(request.encode_to_vec().as_slice()).unwrap();
            request::route_durable_request(&streams, &responses, &state, request)
                .await
                .unwrap();
            let response = received.recv().await.unwrap().unwrap();
            state.lock().await.validate_response(&response).unwrap();
            let Some(invocation_response::Response::InputAck(ack)) = response.response else {
                panic!("producer terminal must acknowledge its exact sequence");
            };
            assert_eq!(ack.transport_stream_id, 7);
            assert_eq!(ack.highest_contiguous_sequence, 2);
            assert_eq!(ack.logical_item_count, 1);
            assert_eq!(ack.durable_stream_id, Some(handle.stream_id.0.into()));
            let mut reader = streams.producer.catch_up(handle, None).await.unwrap();
            for byte in [17, 255] {
                assert_eq!(
                    reader.next().await.unwrap().unwrap().payload,
                    CommittedProducerStreamEventPayload::PackedU8(byte)
                );
            }
            let event = reader.next().await.unwrap().unwrap();
            assert_eq!(ack.resulting_offset, event.offset.as_bytes().to_vec());
            assert_eq!(event.producer_sequence, 2);
            assert_eq!(event.terminal_author, Some(author));
            assert_eq!(event.terminal_origin, Some(StreamTerminalOrigin::Source));
            assert_eq!(
                event.payload,
                CommittedProducerStreamEventPayload::Terminal(terminal.clone())
            );
            assert!(reader.next().await.unwrap().is_none());
            assert!(
                !matches!(
                    event.payload,
                    CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Failed(
                        StreamError::Cancelled
                    ))
                ),
                "a writer ending does not synthesize invocation cancellation"
            );
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn client_output_consumer_cannot_forge_a_producer_terminal() {
    use golem_api_grpc::proto::golem::worker::{StreamDirection, StreamEnd};
    for terminal in [
        StreamTerminal::Finished,
        StreamTerminal::Failed(StreamError::Cancelled),
    ] {
        let (streams, state, handle) = routed_stream_session(SessionStreamRole::Output).await;
        let before = streams.oplog.current_oplog_index().await;
        let (responses, mut received) = InvocationSessionSender::channel(1);
        let result = request::route_durable_request(
            &streams,
            &responses,
            &state,
            InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 7,
                    durable_stream_id: Some(handle.stream_id.0.into()),
                    epoch: 1,
                    direction: StreamDirection::Output as i32,
                    authored_by: golem_api_grpc::proto::golem::worker::StreamTerminalAuthor::Guest
                        as i32,
                    outcome: Some(terminal.try_into().unwrap()),
                    ..Default::default()
                })),
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(streams.oplog.current_oplog_index().await, before);
        assert!(received.try_recv().is_err());
    }
}

#[test]
#[test_r::timeout("30s")]
async fn client_output_cancellation_preserves_author_and_control_origin() {
    use crate::durable_host::durable_stream::CommittedProducerStreamEventPayload;
    use golem_api_grpc::proto::golem::worker::{StreamDirection, StreamEnd};
    use golem_common::model::durable_stream::StreamTerminalOrigin;

    for author in [
        StreamTerminalAuthor::Guest,
        StreamTerminalAuthor::Host,
        StreamTerminalAuthor::Protocol,
    ] {
        let (streams, state, handle) = routed_stream_session(SessionStreamRole::Output).await;
        let terminal = StreamTerminal::ConsumerCancelled {
            details: Some("reader stopped".into()),
        };
        let (responses, mut received) = InvocationSessionSender::channel(1);
        request::route_durable_request(
            &streams,
            &responses,
            &state,
            InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 7,
                    durable_stream_id: Some(handle.stream_id.0.into()),
                    epoch: 1,
                    direction: StreamDirection::Output as i32,
                    authored_by: golem_api_grpc::proto::golem::worker::StreamTerminalAuthor::from(
                        author,
                    ) as i32,
                    outcome: Some(terminal.clone().try_into().unwrap()),
                    ..Default::default()
                })),
            },
        )
        .await
        .unwrap();
        let mut reader = streams.producer.catch_up(handle, None).await.unwrap();
        let event = reader.next().await.unwrap().unwrap();
        assert_eq!(event.terminal_origin, Some(StreamTerminalOrigin::Control));
        assert_eq!(event.terminal_author, Some(author));
        assert_eq!(
            event.payload,
            CommittedProducerStreamEventPayload::Terminal(terminal)
        );
        assert!(reader.next().await.unwrap().is_none());
        assert!(
            received.try_recv().is_err(),
            "consumer control must not synthesize an input ack"
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn malformed_stream_end_is_rejected_before_any_durable_write() {
    use golem_api_grpc::proto::golem::worker::{StreamDirection, StreamEnd};
    for invalid in [
        "missing outcome",
        "empty outcome",
        "missing author",
        "unknown author",
        "missing direction",
        "unknown direction",
    ] {
        let (streams, state, handle) = routed_stream_session(SessionStreamRole::Input).await;
        let mut end = StreamEnd {
            transport_stream_id: 7,
            durable_stream_id: Some(handle.stream_id.0.into()),
            epoch: 1,
            direction: StreamDirection::Input as i32,
            authored_by: golem_api_grpc::proto::golem::worker::StreamTerminalAuthor::Guest as i32,
            outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
            ..Default::default()
        };
        match invalid {
            "missing outcome" => end.outcome = None,
            "empty outcome" => end.outcome = Some(Default::default()),
            "missing author" => end.authored_by = 0,
            "unknown author" => end.authored_by = i32::MAX,
            "missing direction" => end.direction = 0,
            "unknown direction" => end.direction = i32::MAX,
            _ => unreachable!(),
        }
        let before = streams.oplog.current_oplog_index().await;
        let (responses, mut received) = InvocationSessionSender::channel(1);
        assert!(
            request::route_durable_request(
                &streams,
                &responses,
                &state,
                InvocationRequest {
                    request: Some(invocation_request::Request::StreamEnd(end)),
                }
            )
            .await
            .is_err(),
            "{invalid}"
        );
        assert_eq!(
            streams.oplog.current_oplog_index().await,
            before,
            "{invalid}"
        );
        assert!(received.try_recv().is_err());
    }
}

#[test]
fn a_rejection_for_an_unreadable_oplog_carries_the_agent_failure() {
    let unreadable = unreadable();
    let expected: WorkerExecutionError = WorkerExecutorError::from(unreadable.clone()).into();
    assert_eq!(
        response::rejection_worker_error(&SessionError::Unreadable(unreadable)),
        Some(expected)
    );
    assert_eq!(
        response::rejection_worker_error(&SessionError::Failed("boom".to_string())),
        None
    );
}

#[test]
async fn infrastructure_failures_abort_the_attachment_after_queued_frames() {
    use futures::StreamExt;
    let unreadable = unreadable();
    for (failure, expected) in [
        (
            SessionError::Unreadable(unreadable.clone()),
            WorkerExecutorError::from(unreadable),
        ),
        (
            SessionError::from(
                crate::durable_host::durable_stream::StreamStoreError::RecoveryRequired,
            ),
            WorkerExecutorError::recovery_required("durable stream recovery required"),
        ),
    ] {
        let (responses, received) = InvocationSessionSender::channel(3);
        let frame = InvocationResponse::default();
        responses.send(frame.clone()).await.unwrap();
        send_protocol_failure(&responses, failure.clone()).await;
        // A retained producer cannot prolong an aborted attachment or publish a later frame.
        responses.send(InvocationResponse::default()).await.unwrap();
        let mut stream = retained_response_stream(received, ResponseLease::default());
        assert_eq!(stream.next().await.unwrap().unwrap(), frame);
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        assert_eq!(error.message(), expected.to_string());
        assert_eq!(
            WorkerExecutionError::decode(error.details()).unwrap(),
            expected.into()
        );
        assert!(stream.next().await.is_none());
        assert!(responses.send(Default::default()).await.is_err());
    }
}

async fn local_session(oplog: Arc<TestOplog>) -> StreamSession {
    use crate::durable_host::durable_stream::DurableStreamStore;
    use crate::durable_host::durable_stream::tests::identity;
    use crate::services::oplog::Oplog;
    use golem_common::base_model::durable_stream::StreamRegistrationInvocation;

    let identity = identity();
    let oplog: Arc<dyn Oplog> = oplog;
    let producer = DurableStreamStore::load(
        oplog.clone(),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
    .unwrap();
    StreamSession::new(
        producer,
        oplog,
        StreamRegistrationInvocation::Local(identity.invocation.idempotency_key),
        [],
    )
}

/// Ends the attachment on `error` and returns the responses it sent, whether it drained the
/// outputs, and the session terminal it left in the history.
async fn end_attachment(
    error: SessionError,
) -> (
    Vec<Result<InvocationResponse, Status>>,
    bool,
    Option<Result<(), SessionFailure>>,
) {
    let streams = local_session(Arc::default()).await;
    let (responses, mut received) = InvocationSessionSender::channel(8);
    let drained = std::sync::atomic::AtomicBool::new(false);
    end_attachment_on_failure(&streams, &responses, &HashMap::new(), error, async {
        drained.store(true, std::sync::atomic::Ordering::SeqCst);
    })
    .await;
    drop(responses);
    let mut sent = Vec::new();
    while let Some(response) = received.recv().await {
        sent.push(response);
    }
    (
        sent,
        drained.into_inner(),
        streams.persisted_finished().await.unwrap(),
    )
}

fn failure_of(responses: &[Result<InvocationResponse, Status>]) -> &InvocationFailure {
    let [
        Ok(InvocationResponse {
            response:
                Some(invocation_response::Response::Finished(InvocationSessionCompletion {
                    outcome: Some(invocation_session_completion::Outcome::Failure(failure)),
                })),
        }),
    ] = responses
    else {
        panic!("the attachment must finish with one failure, got {responses:?}");
    };
    failure
}

#[test]
async fn only_a_protocol_violation_records_a_failed_session_terminal() {
    let transient = UnreadableOplog {
        error: OplogReadError::source_unavailable(
            crate::services::oplog::OplogReadSource::Archive(0),
            "the archive did not answer",
        ),
        ..unreadable()
    };
    let (sent, drained, terminal) = end_attachment(SessionError::Unreadable(transient)).await;
    assert!(
        sent.is_empty(),
        "the client reattaches on the closed stream"
    );
    assert!(!drained);
    assert_eq!(terminal, None);

    let permanent = unreadable();
    let (sent, drained, terminal) =
        end_attachment(SessionError::Unreadable(permanent.clone())).await;
    let [Err(status)] = sent.as_slice() else {
        panic!("an unreadable attachment must abort: {sent:?}");
    };
    assert_eq!(
        WorkerExecutionError::decode(status.details()).unwrap(),
        WorkerExecutorError::from(permanent).into()
    );
    assert!(!drained);
    assert_eq!(terminal, None);

    let fence = crate::durable_host::durable_stream::tests::test_fence();
    let (sent, drained, terminal) = end_attachment(SessionError::Fenced(fence.clone())).await;
    let [Err(status)] = sent.as_slice() else {
        panic!("a fenced attachment must abort: {sent:?}");
    };
    assert_eq!(
        WorkerExecutionError::decode(status.details()).unwrap(),
        WorkerExecutorError::from(OplogError::Fenced(fence)).into()
    );
    assert!(!drained);
    assert_eq!(terminal, None);

    let stream_id = golem_common::model::durable_stream::StreamId(uuid::Uuid::from_u128(73));
    let (sent, drained, terminal) = end_attachment(SessionError::IncompleteOutput(stream_id)).await;
    let expected = WorkerExecutorError::recovery_required(format!(
        "schema output {stream_id} stopped before its terminal became durable"
    ));
    let [Err(status)] = sent.as_slice() else {
        panic!("incomplete output must abort: {sent:?}");
    };
    assert_eq!(
        WorkerExecutionError::decode(status.details()).unwrap(),
        expected.into()
    );
    assert!(!drained);
    assert_eq!(terminal, None);

    let violation = "input item arrived after its stream ended";
    let (sent, drained, terminal) = end_attachment(SessionError::from(violation)).await;
    let failure = failure_of(&sent);
    assert_eq!(failure.kind, InvocationFailureKind::Protocol as i32);
    assert_eq!(failure.message, violation);
    assert!(drained);
    assert_eq!(
        terminal,
        Some(Err(SessionFailure::Protocol(violation.into())))
    );
}

#[test]
async fn a_result_and_terminal_committed_between_the_reads_are_both_read() {
    use golem_common::base_model::durable_stream::{
        StreamSessionFinishedRecord, StreamSessionRecord,
    };
    use golem_common::model::Timestamp;
    use golem_common::model::oplog::payload::OplogPayload;
    use golem_common::model::oplog::{FinishedResult, OplogEntry};
    use golem_schema::proto::golem::schema::{SchemaValue as ProtoSchemaValue, schema_value};

    let value = ProtoSchemaValue {
        value: Some(schema_value::Value::U64Value(7)),
    };
    let oplog = Arc::new(TestOplog::default());
    let streams = local_session(oplog.clone()).await;
    let record = |record| OplogEntry::StreamSession {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        record: OplogPayload::Inline(Box::new(record)),
        summary: None,
        tool_contract: None,
    };
    oplog.add_after_next_horizon(vec![
        OplogEntry::agent_invocation_finished(
            streams.session_key.idempotency_key,
            FinishedResult::Payload(OplogPayload::Inline(Box::new(
                golem_common::model::AgentInvocationResult::AgentMethod {
                    output: golem_common::schema::SchemaValue::U64(7),
                }
                .into(),
            ))),
            None,
            0,
            golem_common::model::component::ComponentRevision::INITIAL,
            true,
            None,
        ),
        record(StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: streams.session_reference.clone(),
            result: Ok(()),
        })),
    ]);

    let (result, finished) = persisted_result_and_finished(&streams, false)
        .await
        .unwrap();

    assert!(
        result.is_some() || finished.is_none(),
        "a successful terminal must not be read without its result, got {finished:?}"
    );
    let (result, finished) = persisted_result_and_finished(&streams, false)
        .await
        .unwrap();
    assert_eq!(
        result,
        Some((
            invocation_session_result::Result::MethodResult(value),
            vec![]
        ))
    );
    assert_eq!(finished, Some(Ok(())));
}

#[test]
async fn an_undecodable_stored_result_is_a_read_error_at_its_entry() {
    use crate::services::oplog::OplogReadSource;
    use golem_common::base_model::durable_stream::{
        StreamSessionRecord, StreamSessionRemoteResultRecord,
    };

    let (streams, _state, _handle) = routed_stream_session(SessionStreamRole::Output).await;
    streams
        .producer
        .append_session_record(
            None,
            StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: streams.session_reference.clone(),
                result: vec![0xff],
                stream_mappings: vec![],
            }),
        )
        .await
        .unwrap();
    let entry = streams.oplog.current_oplog_index().await;
    assert!(entry > OplogIndex::from_u64(3));
    let tail = entry;

    let error = persisted_invocation_result(&streams, false)
        .await
        .expect_err("an undecodable stored result must not be read as a result");
    let SessionError::Unreadable(unreadable) = &error else {
        panic!("the stored result must fail its agent, got {error:?}");
    };
    assert_eq!(unreadable.agent_id, *streams.producer.agent_id());
    let OplogReadError::Corruption { source, detail } = &unreadable.error else {
        panic!("an undecodable result is corrupt history, got {unreadable:?}");
    };
    assert_eq!(*source, OplogReadSource::Other("durable invocation result"));
    assert!(
        detail.starts_with(&format!(
            "invalid durable invocation result at oplog index {entry}: "
        )),
        "{detail}"
    );
    assert_eq!(streams.oplog.current_oplog_index().await, tail);
}

/// The read error of a Prepared input that does not decode names the entry and the input. It does
/// not show the decoder text, because that text can hold stored values.
#[test]
fn an_undecodable_prepared_input_names_its_entry_without_the_decoder_text() {
    use crate::durable_host::durable_stream::tests::identity;
    use crate::services::oplog::OplogReadSource;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::durable_stream::{
        StartAttemptDescriptor, StreamSessionExpiryPolicy, StreamSessionPreparedRecord,
    };

    let identity = identity();
    let prepared = StreamSessionPreparedRecord {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: identity.invocation.idempotency_key,
        public_session_id: identity.invocation.idempotency_key.to_string(),
        route_scope: None,
        expiry_policy: StreamSessionExpiryPolicy::None,
        expiry_deadline_millis: None,
        attempt: StartAttemptDescriptor {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: identity.invocation.clone(),
            attachment_id: AttachmentId::primary(
                identity.environment_id,
                &identity.agent_id,
                &identity.invocation.idempotency_key,
            )
            .unwrap(),
            expected_callee_fingerprint: identity.fingerprint,
            attempt_id: AttemptId::fresh(),
            invocation: PersistedStreamInvocationDescriptor {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                session_key: identity.invocation.clone(),
                target_component_revision: ComponentRevision::INITIAL,
                target: PersistedInvocationTarget::AgentMethod {
                    method_name: "run".into(),
                },
                invocation_value: vec![0x0a, 0x7f, 0x13, 0x37],
                stream_handles: Vec::new(),
                execution_config: vec![],
                effective_identity: vec![],
            },
            effective_identity: vec![],
            live_join_buffer_events: 8,
        },
        stream_mappings: vec![],
    };

    let error = resumed_input_schema(&prepared)
        .expect_err("the stored input does not decode")
        .at(OplogIndex::from_u64(43));
    assert_eq!(error.agent_id, identity.invocation.callee);
    let OplogReadError::Corruption { source, detail } = &error.error else {
        panic!("an undecodable input is corrupt history, got {error:?}");
    };
    assert_eq!(*source, OplogReadSource::Other("prepared session input"));
    assert_eq!(detail, "invalid prepared session input at oplog index 43");
}

#[test]
async fn a_preparation_failure_is_rejected_unless_the_invocation_is_accepted_and_can_continue() {
    use futures::StreamExt;
    use golem_api_grpc::proto::golem::worker::ResumeAttach;

    let uuid = |low_bits| golem_schema::proto::golem::common::Uuid {
        high_bits: 0,
        low_bits,
    };
    let key = Some(uuid(6));
    let start = InvocationStart {
        method_name: Some("run".into()),
        input: Some(
            golem_schema::proto::golem::schema::SchemaValue::try_from(SchemaValue::Tuple {
                elements: vec![],
            })
            .unwrap(),
        ),
        idempotency_key: Some(golem_common::model::IdempotencyKey::new("prepared".into()).into()),
        ..Default::default()
    };
    let resume = ResumeAttach {
        idempotency_key: key,
        agent_id: Some(AgentId::from_parts(7, 1).into()),
        environment_id: Some(golem_api_grpc::proto::golem::common::EnvironmentId {
            value: Some(uuid(3)),
        }),
        attachment_id: Some(uuid(1)),
        attempt_id: Some(uuid(5)),
        expected_callee_fingerprint: Some(uuid(4)),
        expected_epoch: 1,
        operation: golem_api_grpc::proto::golem::worker::ResumeOperation::Resume as i32,
        ..Default::default()
    };
    for failure in [
        SessionError::Failed("corrupt input history".into()),
        SessionError::Unreadable(unreadable()),
        SessionError::RecoveryRequired,
    ] {
        let recovers = matches!(failure, SessionError::RecoveryRequired);
        let error = failure
            .clone()
            .into_worker_executor_error(WorkerExecutorError::runtime);
        let answers = |queued| {
            [
                (
                    invocation_request::Request::Start(start.clone()),
                    start_preparation_failure(queued, failure.clone(), &start),
                ),
                (
                    invocation_request::Request::ResumeAttach(resume.clone()),
                    resume_preparation_failure(
                        queued,
                        error.clone(),
                        (resume.idempotency_key, resume.agent_id),
                    ),
                ),
            ]
        };

        // Before the decision, each request gets a rejection that ends its session. An ordinary
        // start has no final invocation ID yet; a resume echoes the ID it requested. The caller
        // repeats a resume that meets a recovering runtime, so that resume is not rejected.
        let mut aborted_answers = Vec::from(answers(true));
        for (request, answer) in answers(false) {
            let resumed = matches!(request, invocation_request::Request::ResumeAttach(_));
            if resumed && recovers {
                aborted_answers.push((request, answer));
                continue;
            }
            let rejection = answer.unwrap();
            let mut state = InvocationSessionState::default();
            state
                .validate_trusted_request(&InvocationRequest {
                    request: Some(request),
                })
                .unwrap();
            state.validate_response(&rejection).unwrap();
            assert!(state.is_complete());
            let Some(invocation_response::Response::Rejected(rejected)) = rejection.response else {
                panic!("expected a rejection, got {rejection:?}");
            };
            assert_eq!(rejected.idempotency_key, if resumed { key } else { None });
            assert_eq!(
                rejected.agent_id,
                resumed.then(|| AgentId::from_parts(7, 1).into())
            );
            if resumed || matches!(failure, SessionError::Unreadable(_)) {
                assert_eq!(rejected.worker_error, Some(error.clone().into()));
            }
        }

        // An aborted attachment ends with the cause instead of a frame.
        for (_, answer) in aborted_answers {
            let (responses, received) = InvocationSessionSender::channel(1);
            send_or_abort(&responses, answer).await;
            let mut stream = retained_response_stream(received, ResponseLease::default());
            let aborted = stream.next().await.unwrap().unwrap_err();
            assert_eq!(aborted.message(), error.to_string());
            assert_eq!(
                WorkerExecutionError::decode(aborted.details()).unwrap(),
                error.clone().into()
            );
            assert!(stream.next().await.is_none());
        }
    }
}

#[test]
async fn only_a_fence_revokes_an_attachment_and_an_unreadable_authority_aborts_it() {
    use futures::StreamExt;

    let details = "the durable attachment was fenced by a later epoch";
    // A detach fences the attachment, which the client sees as a revocation.
    let (streams, _, _) =
        routed_stream_session_on(Arc::new(TestOplog::default()), SessionStreamRole::Output).await;
    let (responses, received) = InvocationSessionSender::channel(2);
    assert!(!end_unless_current_attachment(&responses, &streams, details).await);
    assert!(streams.detach_current().await.unwrap());
    assert!(end_unless_current_attachment(&responses, &streams, details).await);
    drop(responses);
    let mut stream = retained_response_stream(received, ResponseLease::default());
    assert_eq!(
        stream.next().await.unwrap().unwrap().response,
        Some(invocation_response::Response::AttachmentRevoked(
            golem_api_grpc::proto::golem::worker::AttachmentRevoked {
                details: details.to_string(),
            }
        ))
    );
    assert!(stream.next().await.is_none());

    // A failed read of the attachment authority is no replacement: it aborts with its cause.
    for failure in [
        SessionError::Unreadable(unreadable()),
        SessionError::Failed("attachment authority read failed".into()),
    ] {
        let oplog = Arc::new(TestOplog::default());
        let (streams, _, _) =
            routed_stream_session_on(oplog.clone(), SessionStreamRole::Output).await;
        oplog.make_session_status_unreadable(failure.clone());
        let (responses, received) = InvocationSessionSender::channel(2);
        assert!(end_unless_current_attachment(&responses, &streams, details).await);
        let mut stream = retained_response_stream(received, ResponseLease::default());
        let aborted = stream.next().await.unwrap().unwrap_err();
        let expected = failure.into_worker_executor_error(WorkerExecutorError::runtime);
        assert_eq!(aborted.message(), expected.to_string());
        assert_eq!(
            WorkerExecutionError::decode(aborted.details()).unwrap(),
            expected.into()
        );
        assert!(stream.next().await.is_none());
    }
}
