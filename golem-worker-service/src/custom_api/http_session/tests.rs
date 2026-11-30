use super::*;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use golem_api_grpc::proto::golem::common::EnvironmentId;
use golem_api_grpc::proto::golem::worker::{
    AgentId as ProtoAgentId, DurableStreamHandle, DurableStreamMapping, IdempotencyKey,
    InputStreamAck, InputStreamHighWater, InvocationAccepted, InvocationFailure,
    InvocationFailureKind, InvocationRejected, InvocationRejectionReason, InvocationRequest,
    InvocationResponse, InvocationSessionCompletion, OutputStreamItem, ResumeAttach,
    ResumeOperation, StreamDirection, StreamEnd, StreamInvocationIdentity, StreamMappingRole,
    StreamTerminalAuthor, input_stream_item, invocation_request, invocation_response,
};
use golem_api_grpc::proto::golem::worker::{
    invocation_session_completion, invocation_session_result,
};
use golem_common::model::durable_stream::{StreamError, StreamTerminal};
use golem_common::model::{AgentId, InvocationId, OwnedAgentId};
use golem_schema::proto::golem::common::{Empty, Uuid};
use golem_schema::proto::golem::schema::{
    ListValue, SchemaValue, SchemaValueStreamReference, schema_value,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::time::{Duration, timeout};
use tonic::Status;

use crate::service::worker::{
    InvocationRequestStream, InvocationResponseStream, WorkerServiceError,
};
use test_r::{test, timeout as test_timeout};

type ResponseSender = mpsc::Sender<Result<InvocationResponse, Status>>;

enum Call {
    Start(Box<InvocationStart>, InvocationRequestStream),
    Resume(Box<ResumeAttach>, InvocationRequestStream),
}

struct ScriptTransport {
    calls: mpsc::UnboundedSender<Call>,
    responses: Mutex<VecDeque<Result<InvocationResponseStream, WorkerServiceError>>>,
    cleanups: mpsc::UnboundedSender<(OwnedAgentId, InvocationId)>,
    cleanup_gate: Arc<Semaphore>,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl SessionTransport for ScriptTransport {
    async fn start(
        &self,
        start: InvocationStart,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError> {
        self.calls.send(Call::Start(Box::new(start), tail)).unwrap();
        self.responses
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| Err(WorkerServiceError::Internal("missing start script".into())))
    }

    async fn resume(
        &self,
        resume: ResumeAttach,
        tail: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerServiceError> {
        self.calls
            .send(Call::Resume(Box::new(resume), tail))
            .unwrap();
        self.responses
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| Err(WorkerServiceError::Internal("missing resume script".into())))
    }

    async fn cleanup(&self, agent: OwnedAgentId, key: InvocationId) -> CleanupOutcome {
        let _ = self.cleanups.send((agent, key));
        let _ = self.cleanup_gate.acquire().await;
        CleanupOutcome::FinishedUnconfirmed
    }
}

pub(in crate::custom_api) struct Harness {
    transport: Arc<ScriptTransport>,
    calls: mpsc::UnboundedReceiver<Call>,
    cleanups: mpsc::UnboundedReceiver<(OwnedAgentId, InvocationId)>,
    pub(in crate::custom_api) response_txs: Vec<ResponseSender>,
}

impl Harness {
    pub(in crate::custom_api) fn start_session(&self) -> HttpSession {
        HttpSession::start_with_transport(start(), self.transport.clone(), limits()).unwrap()
    }

    pub(in crate::custom_api) async fn reject_start(&self, error: WorkerServiceError) {
        self.transport.responses.lock().await.push_front(Err(error));
    }
}

struct ReadyCountingStream {
    inner: tokio_stream::wrappers::ReceiverStream<Result<InvocationResponse, Status>>,
    ready: Arc<AtomicUsize>,
}

impl Stream for ReadyCountingStream {
    type Item = Result<InvocationResponse, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = Pin::new(&mut self.inner).poll_next(cx);
        if matches!(result, Poll::Ready(Some(_))) {
            self.ready.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
}

fn counting_harness() -> (Harness, Arc<AtomicUsize>) {
    let (call_tx, calls) = mpsc::unbounded_channel();
    let (cleanup_tx, cleanups) = mpsc::unbounded_channel();
    let (tx, rx) = mpsc::channel(16);
    let ready = Arc::new(AtomicUsize::new(0));
    let stream = ReadyCountingStream {
        inner: tokio_stream::wrappers::ReceiverStream::new(rx),
        ready: ready.clone(),
    };
    let harness = Harness {
        transport: Arc::new(ScriptTransport {
            calls: call_tx,
            responses: Mutex::new(VecDeque::from([Ok(
                Box::pin(stream) as InvocationResponseStream
            )])),
            cleanups: cleanup_tx,
            cleanup_gate: Arc::new(Semaphore::new(1)),
        }),
        calls,
        cleanups,
        response_txs: vec![tx],
    };
    (harness, ready)
}

pub(in crate::custom_api) fn harness(attempts: usize) -> Harness {
    harness_with_cleanup_permits(attempts, 1)
}

fn harness_with_cleanup_permits(attempts: usize, cleanup_permits: usize) -> Harness {
    let (call_tx, calls) = mpsc::unbounded_channel();
    let (cleanup_tx, cleanups) = mpsc::unbounded_channel();
    let mut response_txs = Vec::new();
    let mut responses = VecDeque::new();
    for _ in 0..attempts {
        let (tx, rx) = mpsc::channel(16);
        response_txs.push(tx);
        responses.push_back(Ok(
            Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
                as Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send>>,
        ));
    }
    Harness {
        transport: Arc::new(ScriptTransport {
            calls: call_tx,
            responses: Mutex::new(responses),
            cleanups: cleanup_tx,
            cleanup_gate: Arc::new(Semaphore::new(cleanup_permits)),
        }),
        calls,
        cleanups,
        response_txs,
    }
}

fn uuid(n: u64) -> Uuid {
    Uuid {
        high_bits: 0,
        low_bits: n,
    }
}

fn proto_agent() -> ProtoAgentId {
    AgentId::from_parts(7, 20).into()
}

/// The agent of the session in its environment, which the accepted response names.
fn owned_agent() -> OwnedAgentId {
    OwnedAgentId::new(
        golem_common::model::environment::EnvironmentId::try_from(EnvironmentId {
            value: Some(uuid(3)),
        })
        .unwrap(),
        &AgentId::try_from(proto_agent()).unwrap(),
    )
}

fn key() -> Uuid {
    uuid(6)
}

fn stream_value(id: u64) -> SchemaValue {
    SchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id: id },
        )),
    }
}

fn start() -> InvocationStart {
    InvocationStart {
        target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
            target: Some(
                golem_api_grpc::proto::golem::worker::agent_target::Target::Id(proto_agent()),
            ),
        }),
        environment_id: Some(EnvironmentId {
            value: Some(uuid(3)),
        }),
        method_name: Some("run".into()),
        input: Some(stream_value(INPUT_STREAM_ID)),
        idempotency_key: Some(IdempotencyKey {
            value: "private-final-key".into(),
        }),
        request_key: Some(golem_common::model::InvocationRequestKey::external(None, None).into()),
        ..Default::default()
    }
}

fn mapping(high_water: Option<u64>) -> DurableStreamMapping {
    DurableStreamMapping {
        transport_stream_id: INPUT_STREAM_ID,
        handle: Some(DurableStreamHandle {
            format_version: 1,
            stream_id: Some(uuid(101)),
            producer_generation: 0,
            producer_environment_id: Some(EnvironmentId {
                value: Some(uuid(3)),
            }),
            producer: Some(proto_agent()),
            expected_producer_fingerprint: Some(uuid(4)),
            source_invocation: Some(StreamInvocationIdentity {
                callee_environment_id: Some(EnvironmentId {
                    value: Some(uuid(3)),
                }),
                callee: Some(proto_agent()),
                callee_fingerprint: Some(uuid(4)),
                idempotency_key: Some(key()),
            }),
            component_revision: Some(12),
            element_schema_fingerprint: vec![5; 32],
        }),
        high_water: high_water.map(|sequence| InputStreamHighWater {
            highest_contiguous_sequence: sequence,
            resulting_offset: offset(sequence),
            terminal: false,
            server_outcome: None,
        }),
        role: StreamMappingRole::Input as i32,
        tool_byte_stream_role: None,
    }
}

fn output_mapping() -> DurableStreamMapping {
    let mut mapping = mapping(None);
    mapping.transport_stream_id = 9;
    mapping.role = StreamMappingRole::Output as i32;
    mapping.handle.as_mut().unwrap().stream_id = Some(uuid(109));
    mapping
}

pub(in crate::custom_api) fn stream_result() -> InvocationResponse {
    response(invocation_response::Response::Result(
        golem_api_grpc::proto::golem::worker::InvocationSessionResult {
            result: Some(invocation_session_result::Result::MethodResult(
                stream_value(9),
            )),
            agent_id: Some(proto_agent()),
            idempotency_key: Some(key()),
            component_revision: Some(12),
            new_stream_mappings: vec![output_mapping()],
            ..Default::default()
        },
    ))
}

fn scalar_result() -> InvocationResponse {
    response(invocation_response::Response::Result(
        golem_api_grpc::proto::golem::worker::InvocationSessionResult {
            result: Some(invocation_session_result::Result::MethodResult(
                SchemaValue {
                    value: Some(schema_value::Value::U8Value(1)),
                },
            )),
            agent_id: Some(proto_agent()),
            idempotency_key: Some(key()),
            component_revision: Some(12),
            ..Default::default()
        },
    ))
}

fn output_item(sequence: u64) -> InvocationResponse {
    response(invocation_response::Response::OutputItem(
        OutputStreamItem {
            transport_stream_id: 9,
            producer_sequence: sequence,
            value: Some(SchemaValue {
                value: Some(schema_value::Value::U8Value(7)),
            }),
            durable_stream_id: Some(uuid(109)),
            durable_offset: offset(sequence),
            epoch: 1,
            logical_item_count: 1,
            ..Default::default()
        },
    ))
}

fn producer_cancel(sequence: u64) -> InvocationResponse {
    response(invocation_response::Response::StreamEnd(StreamEnd {
        transport_stream_id: 9,
        producer_sequence: sequence,
        direction: StreamDirection::Output as i32,
        authored_by: StreamTerminalAuthor::Guest as i32,
        outcome: Some(
            StreamTerminal::ConsumerCancelled { details: None }
                .try_into()
                .unwrap(),
        ),
        durable_stream_id: Some(uuid(109)),
        durable_offset: offset(sequence),
        epoch: 1,
    }))
}

pub(in crate::custom_api) fn accepted(epoch: u64, high_water: Option<u64>) -> InvocationResponse {
    response(invocation_response::Response::Accepted(
        InvocationAccepted {
            agent_id: Some(proto_agent()),
            idempotency_key: Some(key()),
            component_revision: Some(12),
            attachment_id: Some(uuid(1)),
            attempt_id: Some(uuid(epoch + 1)),
            epoch,
            stream_mappings: vec![mapping(high_water)],
            environment_id: Some(EnvironmentId {
                value: Some(uuid(3)),
            }),
            callee_fingerprint: Some(uuid(4)),
            method_name: Some("run".into()),
            tool_name: None,
            command_path: vec![],
            joined_origin_observer: false,
            terminal_cursor_stream_ids: vec![],
            captured_method_input: None,
        },
    ))
}

fn resumed_accepted(resume: &ResumeAttach, high_water: Option<u64>) -> InvocationResponse {
    let mut response = accepted(resume.expected_epoch + 1, high_water);
    let Some(invocation_response::Response::Accepted(accepted)) = response.response.as_mut() else {
        unreachable!()
    };
    accepted.attempt_id = resume.attempt_id;
    response
}

fn response(value: invocation_response::Response) -> InvocationResponse {
    InvocationResponse {
        response: Some(value),
    }
}
fn rejected(reason: InvocationRejectionReason) -> InvocationResponse {
    response(invocation_response::Response::Rejected(
        InvocationRejected {
            reason: reason as i32,
            error: format!("{reason:?}"),
            idempotency_key: Some(key()),
            agent_id: Some(proto_agent()),
            component_revision: Some(12),
            worker_error: None,
        },
    ))
}
fn offset(n: u64) -> Vec<u8> {
    let mut v = vec![0; 24];
    v[0] = 1;
    v[8..16].copy_from_slice(&n.to_be_bytes());
    v
}
fn ack(sequence: u64, epoch: u64) -> InvocationResponse {
    response(invocation_response::Response::InputAck(InputStreamAck {
        transport_stream_id: 1,
        highest_contiguous_sequence: sequence,
        logical_item_count: 1,
        durable_stream_id: Some(uuid(101)),
        resulting_offset: offset(sequence),
        epoch,
        new_stream_mappings: vec![],
    }))
}
fn finished() -> InvocationResponse {
    response(invocation_response::Response::Finished(
        InvocationSessionCompletion {
            outcome: Some(invocation_session_completion::Outcome::Success(Empty {})),
        },
    ))
}
fn failed() -> InvocationResponse {
    response(invocation_response::Response::Finished(
        InvocationSessionCompletion {
            outcome: Some(invocation_session_completion::Outcome::Failure(
                InvocationFailure {
                    kind: InvocationFailureKind::Execution as i32,
                    code: "failed".into(),
                    message: "failed".into(),
                    worker_error: None,
                },
            )),
        },
    ))
}
fn limits() -> HttpSessionLimits {
    HttpSessionLimits {
        retry_delay: Duration::ZERO,
        retry_deadline: Duration::from_secs(2),
        cleanup_timeout: Duration::from_millis(100),
        ..Default::default()
    }
}
async fn send(tx: &ResponseSender, r: InvocationResponse) {
    tx.send(Ok(r)).await.unwrap();
}
async fn event(session: &mut HttpSession) -> HttpSessionEvent {
    timeout(Duration::from_secs(1), session.events.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn call(calls: &mut mpsc::UnboundedReceiver<Call>) -> Call {
    timeout(Duration::from_secs(1), calls.recv())
        .await
        .unwrap()
        .unwrap()
}
fn input(req: InvocationRequest) -> invocation_request::Request {
    req.request.unwrap()
}

fn corpus_case(id: &str) -> Value {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    )))
    .unwrap();
    corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing shared vector {id}"))
        .clone()
}

fn decode_hex(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn output_bytes(sequence: u64, bytes: &[u8], epoch: u64) -> InvocationResponse {
    let mut response = output_item(sequence);
    let Some(invocation_response::Response::OutputItem(item)) = response.response.as_mut() else {
        unreachable!()
    };
    item.value = Some(SchemaValue {
        value: Some(schema_value::Value::ListValue(ListValue {
            elements: bytes
                .iter()
                .map(|byte| SchemaValue {
                    value: Some(schema_value::Value::U8Value(u32::from(*byte))),
                })
                .collect(),
        })),
    });
    item.epoch = epoch;
    response
}

fn output_end(sequence: u64, epoch: u64) -> InvocationResponse {
    response(invocation_response::Response::StreamEnd(StreamEnd {
        transport_stream_id: 9,
        producer_sequence: sequence,
        direction: StreamDirection::Output as i32,
        authored_by: StreamTerminalAuthor::Guest as i32,
        outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
        durable_stream_id: Some(uuid(109)),
        durable_offset: offset(sequence),
        epoch,
    }))
}

fn event_bytes(event: HttpSessionEvent) -> Option<Vec<u8>> {
    let HttpSessionEvent::OutputItem(item) = event else {
        return None;
    };
    let Some(schema_value::Value::ListValue(value)) = item.value.and_then(|value| value.value)
    else {
        panic!("canonical HTTP output was not list<u8>")
    };
    Some(
        value
            .elements
            .into_iter()
            .map(|value| match value.value.unwrap() {
                schema_value::Value::U8Value(byte) => byte as u8,
                _ => panic!("canonical HTTP output contained a non-byte"),
            })
            .collect(),
    )
}

#[test]
#[test_timeout("10s")]
async fn closed_request_channel_preserves_pending_response_completion() {
    let mut h = harness(1);
    let mut session = h.start_session();
    let Call::Start(_, tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));
    drop(tail);
    session
        .input
        .send_chunk(b"late input".to_vec())
        .await
        .unwrap();
    // The executor can stop consuming input before its response is delivered.
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    send(
        &h.response_txs[0],
        response(invocation_response::Response::StreamEnd(StreamEnd {
            transport_stream_id: INPUT_STREAM_ID,
            producer_sequence: 0,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::ConsumerCancelled { details: None }
                    .try_into()
                    .unwrap(),
            ),
            durable_stream_id: Some(uuid(101)),
            durable_offset: offset(0),
            epoch: 1,
        })),
    )
    .await;
    send(&h.response_txs[0], scalar_result()).await;
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    let completion = event(&mut session).await;
    assert!(
        matches!(completion, HttpSessionEvent::Finished(_)),
        "{completion:?}"
    );
    assert!(h.calls.try_recv().is_err());
}

#[test]
#[test_timeout("10s")]
async fn input_is_held_until_acceptance_and_empty_chunk_is_not_eof() {
    let mut h = harness(1);
    let prepared = start();
    let mut session =
        HttpSession::start_with_transport(prepared.clone(), h.transport.clone(), limits()).unwrap();
    session.input.send_chunk(vec![7]).await.unwrap();
    session.input.send_chunk(Vec::new()).await.unwrap();
    session.input.finish().await.unwrap();
    let Call::Start(sent_start, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(*sent_start, prepared);
    assert!(
        timeout(Duration::from_millis(30), tail.next())
            .await
            .is_err(),
        "input escaped before Accepted"
    );
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));
    for (sequence, expected) in [(0, vec![7]), (1, vec![])] {
        let invocation_request::Request::InputItem(item) = input(
            timeout(Duration::from_secs(1), tail.next())
                .await
                .unwrap()
                .unwrap(),
        ) else {
            panic!("expected item")
        };
        assert_eq!(item.sequence, sequence);
        let input_stream_item::Payload::Value(value) = item.payload.unwrap() else {
            panic!("packed payload")
        };
        let Some(schema_value::Value::ListValue(value)) = value.value else {
            panic!("not list<u8>")
        };
        assert_eq!(
            value
                .elements
                .into_iter()
                .map(|v| match v.value.unwrap() {
                    schema_value::Value::U8Value(v) => v as u8,
                    _ => panic!(),
                })
                .collect::<Vec<_>>(),
            expected
        );
    }
    let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap()) else {
        panic!("expected EOF")
    };
    assert_eq!(end.producer_sequence, 2);
}

#[test]
#[test_timeout("10s")]
async fn credits_bound_producers_until_ack_releases_a_frame() {
    let mut h = harness(1);
    let mut l = limits();
    l.retained_input_frames = 1;
    l.retained_input_bytes = 136;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(vec![1]).await.unwrap();
    let invocation_request::Request::InputItem(_) = input(tail.next().await.unwrap()) else {
        panic!()
    };
    let mut producer = tokio::spawn({
        let i = session.input.clone();
        async move { i.send_chunk(vec![]).await }
    });
    assert!(
        timeout(Duration::from_millis(30), &mut producer)
            .await
            .is_err()
    );
    send(&h.response_txs[0], ack(0, 1)).await;
    timeout(Duration::from_secs(1), producer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
#[test_timeout("10s")]
async fn lost_ack_resume_high_water_suppresses_only_persisted_frames() {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut first_tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(vec![10]).await.unwrap();
    session.input.send_chunk(vec![11]).await.unwrap();
    for _ in 0..2 {
        first_tail.next().await.unwrap();
    }
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, mut resumed_tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.expected_epoch, 1);
    send(&h.response_txs[0], resumed_accepted(&resume, Some(0))).await;
    let invocation_request::Request::InputItem(item) = input(
        timeout(Duration::from_secs(1), resumed_tail.next())
            .await
            .unwrap()
            .unwrap(),
    ) else {
        panic!()
    };
    assert_eq!((item.sequence, item.epoch), (1, 2));
    assert!(
        timeout(Duration::from_millis(30), resumed_tail.next())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn lost_resume_acceptance_replays_the_exact_attempt() {
    let mut h = harness(3);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));

    let Call::Resume(first, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(first.operation(), ResumeOperation::Resume);
    // The executor accepted this attempt, but its reply was lost with the transport.
    drop(h.response_txs.remove(0));
    let Call::Resume(replayed, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(*replayed, *first);
    send(&h.response_txs[0], resumed_accepted(&replayed, None)).await;
    session.input.dispose().await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    send(&h.response_txs[0], ack(0, replayed.expected_epoch + 1)).await;
    send(&h.response_txs[0], scalar_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
}

#[test]
#[test_timeout("10s")]
async fn definite_attached_rejection_switches_resume_to_takeover() {
    let mut h = harness(3);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.operation(), ResumeOperation::Resume);
    send(
        &h.response_txs[0],
        rejected(InvocationRejectionReason::InvalidAttachmentState),
    )
    .await;
    let Call::Resume(takeover, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(takeover.operation(), ResumeOperation::Takeover);
    assert_ne!(takeover.attempt_id, resume.attempt_id);
    assert_eq!(takeover.expected_epoch, resume.expected_epoch);
    send(&h.response_txs[1], resumed_accepted(&takeover, None)).await;
    session.input.dispose().await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    send(&h.response_txs[1], ack(0, takeover.expected_epoch + 1)).await;
    send(&h.response_txs[1], scalar_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[1], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
}

#[test]
#[test_timeout("10s")]
async fn definite_takeover_rejection_switches_back_to_resume_without_changing_epoch() {
    let mut h = harness(4);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(
        &h.response_txs[0],
        rejected(InvocationRejectionReason::InvalidAttachmentState),
    )
    .await;
    let Call::Resume(takeover, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(takeover.operation(), ResumeOperation::Takeover);
    send(
        &h.response_txs[1],
        rejected(InvocationRejectionReason::InvalidAttachmentState),
    )
    .await;
    let Call::Resume(retry, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(retry.operation(), ResumeOperation::Resume);
    assert_eq!(retry.expected_epoch, resume.expected_epoch);
    assert_eq!(takeover.expected_epoch, resume.expected_epoch);
    assert_ne!(retry.attempt_id, takeover.attempt_id);

    send(&h.response_txs[2], resumed_accepted(&retry, None)).await;
    session.input.dispose().await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    send(&h.response_txs[2], ack(0, retry.expected_epoch + 1)).await;
    send(&h.response_txs[2], scalar_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[2], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
}

#[test]
#[test_timeout("10s")]
async fn stale_resume_epoch_fails_and_never_starts_again() {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    let Call::Resume(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Protocol(_))
    ));
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn first_acceptance_lost_fails_without_resume_or_second_start() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    drop(h.response_txs.remove(0));
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::TransportUnavailable)
    ));
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn cancellation_while_awaiting_acceptance_cleans_prepared_identity() {
    let mut h = harness(1);
    let mut prepared = start();
    prepared.idempotency_key = Some(golem_api_grpc::proto::golem::worker::IdempotencyKey {
        value: "raw-request-key-not-final".into(),
    });
    let mut session =
        HttpSession::start_with_transport(prepared, h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    session.cancellation.cancel();
    // Cancellation keeps the one Start exchange alive briefly so cleanup cannot race a worker
    // that has not yet been created.
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    ));
    let (agent, key) = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent, owned_agent());
    assert_eq!(key, InvocationId::from(self::key()));
}

#[test]
#[test_timeout("10s")]
async fn sender_eof_is_not_cancellation() {
    let mut h = harness(1);
    let session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    let HttpSession {
        input,
        mut events,
        cancellation,
    } = session;
    drop(input);
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap(),
        HttpSessionEvent::Accepted(_)
    ));
    assert!(
        timeout(Duration::from_millis(50), events.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
    cancellation.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap(),
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
}

#[test]
#[test_timeout("10s")]
async fn explicit_success_does_not_cleanup() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.dispose().await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    send(&h.response_txs[0], ack(0, 1)).await;
    let result = golem_api_grpc::proto::golem::worker::InvocationSessionResult {
        result: Some(invocation_session_result::Result::MethodResult(
            SchemaValue {
                value: Some(schema_value::Value::U8Value(1)),
            },
        )),
        agent_id: Some(proto_agent()),
        idempotency_key: Some(key()),
        component_revision: Some(12),
        ..Default::default()
    };
    send(
        &h.response_txs[0],
        response(invocation_response::Response::Result(result)),
    )
    .await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn finished_failure_does_not_cleanup() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.dispose().await.unwrap();
    let _ = tail.next().await.unwrap();
    send(&h.response_txs[0], ack(0, 1)).await;
    send(&h.response_txs[0], scalar_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], failed()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn rejected_start_cleans_up_its_prepared_unkeyed_identity_exactly_once() {
    let mut h = harness(1);
    let prepared = start();
    let Some(golem_common::model::InvocationRequestKey::Unkeyed(uuid)) = prepared
        .request_key
        .clone()
        .map(|key| golem_common::model::InvocationRequestKey::try_from(key).unwrap())
    else {
        panic!("test start is unkeyed")
    };
    let mut session =
        HttpSession::start_with_transport(prepared, h.transport.clone(), limits()).unwrap();
    let _ = call(&mut h.calls).await;
    send(
        &h.response_txs[0],
        response(invocation_response::Response::Rejected(
            InvocationRejected {
                reason: InvocationRejectionReason::Validation as i32,
                error: "rejected".into(),
                idempotency_key: Some(key()),
                agent_id: Some(proto_agent()),
                component_revision: None,
                worker_error: None,
            },
        )),
    )
    .await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Rejected)
    ));
    let (agent, key) = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent, owned_agent());
    assert_eq!(key, InvocationId(uuid));
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

fn rejected_resume(
    worker_error: Option<golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError>,
) -> InvocationResponse {
    response(invocation_response::Response::Rejected(
        InvocationRejected {
            reason: InvocationRejectionReason::Internal as i32,
            error: "resume refused".into(),
            idempotency_key: Some(key()),
            agent_id: Some(proto_agent()),
            component_revision: None,
            worker_error,
        },
    ))
}

/// Starts a session, loses its transport after the first acceptance, and answers the Resume
/// with `refusal`. Returns the session and the harness that records cleanup calls.
async fn session_with_refused_resume(refusal: InvocationResponse) -> (HttpSession, Harness) {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    let Call::Resume(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], refusal).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Rejected)
    ));
    (session, h)
}

fn refused_with_runtime_error(
    oplog_read: Option<golem_api_grpc::proto::golem::worker::v1::oplog_read_failure::Kind>,
) -> InvocationResponse {
    use golem_api_grpc::proto::golem::worker::v1::{
        OplogReadFailure, RuntimeError, WorkerExecutionError, worker_execution_error,
    };
    rejected_resume(Some(WorkerExecutionError {
        error: Some(worker_execution_error::Error::RuntimeError(RuntimeError {
            details: "oplog entry 43 has unknown serialization version 255".into(),
            oplog_read: oplog_read.map(|kind| OplogReadFailure { kind: Some(kind) }),
        })),
    }))
}

/// The cleanups that the session made, read after the session task ended. The task owns the
/// last other references to the transport, so the cleanup channel closes only after the task
/// passed its only cleanup decision. The session, the calls and the response senders stay open
/// meanwhile, so nothing but the refusal ends the session.
async fn cleanups_after_the_session_ended(
    session: HttpSession,
    h: Harness,
) -> Vec<(OwnedAgentId, InvocationId)> {
    let Harness {
        transport,
        calls,
        cleanups,
        response_txs,
    } = h;
    drop(transport);
    let made = timeout(
        Duration::from_secs(5),
        tokio_stream::wrappers::UnboundedReceiverStream::new(cleanups).collect::<Vec<_>>(),
    )
    .await
    .expect("the session task ends after a refused Resume");
    drop((session, calls, response_txs));
    made
}

fn resume_failed(
    reason: golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError,
) -> InvocationResponse {
    use golem_api_grpc::proto::golem::worker::v1::{
        FailedToResumeAgent, WorkerExecutionError, worker_execution_error,
    };
    rejected_resume(Some(WorkerExecutionError {
        error: Some(worker_execution_error::Error::FailedToResumeAgent(
            Box::new(FailedToResumeAgent {
                agent_id: Some(proto_agent()),
                reason: Some(Box::new(reason)),
            }),
        )),
    }))
}

fn read_failure(
    kind: golem_api_grpc::proto::golem::worker::v1::oplog_read_failure::Kind,
) -> golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError {
    use golem_api_grpc::proto::golem::worker::v1::{
        OplogReadFailure, RuntimeError, WorkerExecutionError, worker_execution_error,
    };
    WorkerExecutionError {
        error: Some(worker_execution_error::Error::RuntimeError(RuntimeError {
            details: "oplog entry 43 has unknown serialization version 255".into(),
            oplog_read: Some(OplogReadFailure { kind: Some(kind) }),
        })),
    }
}

fn unavailable_read() -> golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError {
    use golem_api_grpc::proto::golem::worker::v1::{OplogReadUnavailable, oplog_read_failure};
    read_failure(oplog_read_failure::Kind::Unavailable(
        OplogReadUnavailable { agent_id: None },
    ))
}

/// The two forms of a Resume that the executor refuses because the oplog did not read for a
/// time: a direct rejection and a rejection that wraps the read in a failed resume.
fn transient_read_refusals() -> [InvocationResponse; 2] {
    [
        rejected_resume(Some(unavailable_read())),
        resume_failed(unavailable_read()),
    ]
}

/// A Resume refused because the oplog did not read for a time is not an outcome. The session
/// sends the same Resume again, and the accepted Resume replays the input from the same cursors.
#[test]
#[test_timeout("20s")]
async fn resume_refused_on_an_unreadable_oplog_reattaches_with_the_same_request() {
    futures::stream::iter(transient_read_refusals())
        .for_each(|refusal| async move {
            let described = format!("{refusal:?}");
            let mut h = harness(3);
            let mut session =
                HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
            let Call::Start(_, mut first_tail) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], accepted(1, None)).await;
            let _ = event(&mut session).await;
            session.input.send_chunk(vec![10]).await.unwrap();
            session.input.send_chunk(vec![11]).await.unwrap();
            for _ in 0..2 {
                timeout(Duration::from_secs(1), first_tail.next())
                    .await
                    .unwrap()
                    .unwrap();
            }
            drop(h.response_txs.remove(0));

            let Call::Resume(refused, _) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], refusal).await;
            let Call::Resume(again, mut tail) = call(&mut h.calls).await else {
                panic!("{described} must reattach")
            };
            assert_eq!(*again, *refused, "{described}");
            send(&h.response_txs[1], resumed_accepted(&again, Some(0))).await;
            let invocation_request::Request::InputItem(item) = input(
                timeout(Duration::from_secs(1), tail.next())
                    .await
                    .unwrap()
                    .unwrap(),
            ) else {
                panic!("{described}")
            };
            assert_eq!((item.sequence, item.epoch), (1, 2), "{described}");
            assert!(
                timeout(Duration::from_millis(50), session.events.recv())
                    .await
                    .is_err(),
                "{described} must not end the session"
            );
            assert!(
                timeout(Duration::from_millis(50), h.calls.recv())
                    .await
                    .is_err(),
                "{described} must not reattach again"
            );
        })
        .await;
}

/// Resumes refused because the oplog did not read for a time, until the reattach budget ends,
/// end the session without a cancel or an interrupt.
#[test]
#[test_timeout("20s")]
async fn resumes_refused_on_an_unreadable_oplog_until_exhaustion_neither_cancel_nor_interrupt() {
    let mut h = harness(3);
    let mut l = limits();
    l.max_resume_attempts = 2;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    for (index, refusal) in transient_read_refusals().into_iter().enumerate() {
        let Call::Resume(_, _) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[index], refusal).await;
    }
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::ResumeExhausted)
    ));
    assert_eq!(
        cleanups_after_the_session_ended(session, h).await,
        Vec::new()
    );
}

/// An accepted Resume after a Resume refused on an unreadable oplog restores the right to clean
/// up: a cancellation by the client after the recovery cancels and interrupts once.
#[test]
#[test_timeout("20s")]
async fn cancellation_after_a_recovered_read_refusal_cleans_up_exactly_once() {
    let mut h = harness(3);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    let Call::Resume(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(
        &h.response_txs[0],
        rejected_resume(Some(unavailable_read())),
    )
    .await;
    let Call::Resume(again, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[1], resumed_accepted(&again, None)).await;
    session.input.send_chunk(vec![10]).await.unwrap();
    assert!(matches!(
        input(
            timeout(Duration::from_secs(1), tail.next())
                .await
                .unwrap()
                .unwrap()
        ),
        invocation_request::Request::InputItem(_)
    ));
    drop(session.events);
    let (agent, _) = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent, owned_agent());
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

/// A Resume refused with a runtime error that no transient oplog read caused, for example an
/// incomplete output or an oplog that failed for good, or without a worker error, keeps the right
/// to clean up: the session cleans up once.
#[test]
#[test_timeout("20s")]
async fn resume_refused_without_a_failed_read_still_cleans_up_exactly_once() {
    let failed_for_good =
        golem_service_base::error::worker_executor::WorkerExecutorError::oplog_failed(
            golem_common::model::AgentId::from_parts(7, 43),
            "oplog entry 43 has unknown serialization version 255",
        );
    let refusals = [
        refused_with_runtime_error(None),
        rejected_resume(Some(failed_for_good.into())),
        rejected_resume(None),
        resume_failed(golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError::default()),
    ];
    futures::stream::iter(refusals)
        .for_each(|refusal| async move {
            let described = format!("{refusal:?}");
            let (session, h) = session_with_refused_resume(refusal).await;
            let made = cleanups_after_the_session_ended(session, h).await;
            assert_eq!(made.len(), 1, "{described}");
            assert_eq!(made[0].0, owned_agent(), "{described}");
        })
        .await;
}

#[test]
#[test_timeout("10s")]
async fn dropping_events_cancels_and_cleans_up_exactly_once() {
    let mut h = harness(1);
    let session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    drop(session.events);
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn resume_attempt_cap_cleans_up_exactly_once() {
    let mut h = harness(2);
    let mut l = limits();
    l.max_resume_attempts = 1;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    let _ = call(&mut h.calls).await;
    drop(h.response_txs.remove(0));
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::ResumeExhausted)
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn resume_deadline_cleans_up_exactly_once() {
    let mut h = harness(2);
    let mut l = limits();
    l.retry_delay = Duration::from_secs(1);
    l.retry_deadline = Duration::from_millis(20);
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::ResumeExhausted)
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn oversized_output_fails_and_cleans_up() {
    let mut h = harness(1);
    let mut l = limits();
    l.max_event_bytes = 1;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_item(0)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::RetainedInputLimit)
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
}

#[test]
#[test_timeout("10s")]
async fn output_end_does_not_complete_session_and_it_remains_cancelable() {
    let case = corpus_case("lifecycle-body-eof-still-cancellable");
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    let end = StreamEnd {
        transport_stream_id: 9,
        producer_sequence: 0,
        direction: StreamDirection::Output as i32,
        authored_by: StreamTerminalAuthor::Guest as i32,
        outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
        durable_stream_id: Some(uuid(109)),
        durable_offset: offset(0),
        epoch: 1,
    };
    // Unknown output streams are intentionally rejected; establish it through a result mapping first.
    let mut out = mapping(None);
    out.transport_stream_id = 9;
    out.role = StreamMappingRole::Output as i32;
    out.handle.as_mut().unwrap().stream_id = Some(uuid(109));
    let result = golem_api_grpc::proto::golem::worker::InvocationSessionResult {
        result: Some(invocation_session_result::Result::MethodResult(
            stream_value(9),
        )),
        agent_id: Some(proto_agent()),
        idempotency_key: Some(key()),
        component_revision: Some(12),
        new_stream_mappings: vec![out],
        ..Default::default()
    };
    send(
        &h.response_txs[0],
        response(invocation_response::Response::Result(result)),
    )
    .await;
    let _ = event(&mut session).await;
    send(
        &h.response_txs[0],
        response(invocation_response::Response::StreamEnd(end)),
    )
    .await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    session.input.dispose_output(9).await.unwrap();
    assert!(
        timeout(Duration::from_millis(30), tail.next())
            .await
            .is_err(),
        "disposing a terminal output must be a no-op"
    );
    session.cancellation.cancel();
    let cancelled = matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    );
    assert!(cancelled, "{}", case["id"]);
    assert_eq!(
        !cancelled,
        case["expect"]["successful_eof"].as_bool().unwrap(),
        "{}",
        case["id"]
    );
    let released = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .ok()
        .flatten()
        .is_some();
    assert_eq!(
        released,
        case["expect"]["resources_released"].as_bool().unwrap(),
        "{}",
        case["id"]
    );
    assert_eq!(
        u64::from(released)
            + u64::from(
                timeout(Duration::from_millis(30), h.cleanups.recv())
                    .await
                    .ok()
                    .flatten()
                    .is_some(),
            ),
        case["expect"]["invocation_cancellations"].as_u64().unwrap(),
        "{}",
        case["id"]
    );
}

#[test]
#[test_timeout("10s")]
async fn disposing_delivered_output_uses_consumer_control_and_terminal_disposal_is_a_noop() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_item(0)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::OutputItem(_)
    ));

    session.input.dispose_output(9).await.unwrap();
    let invocation_request::Request::StreamEnd(cancel) = input(tail.next().await.unwrap()) else {
        panic!()
    };
    assert_eq!(cancel.transport_stream_id, 9);
    assert_eq!(cancel.producer_sequence, 0);
    assert_eq!(cancel.direction(), StreamDirection::Output);
    assert_eq!(
        StreamTerminal::try_from(cancel.outcome.clone().unwrap()).unwrap(),
        StreamTerminal::ConsumerCancelled { details: None }
    );
    assert_eq!(cancel.durable_stream_id, Some(uuid(109)));
    assert_eq!(cancel.epoch, 1);
    assert!(cancel.durable_offset.is_empty());

    send(&h.response_txs[0], producer_cancel(1)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    session.input.dispose_output(9).await.unwrap();
    assert!(
        timeout(Duration::from_millis(30), tail.next())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn observed_producer_cancel_is_a_terminal_resume_cursor_after_transport_loss() {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.finish().await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    send(&h.response_txs[0], ack(0, 1)).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_item(0)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], producer_cancel(1)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.cursors.len(), 1);
    assert_eq!(resume.cursors[0].stream_id, Some(uuid(109)));
    assert_eq!(resume.cursors[0].last_observed_offset, Some(offset(1)));
    let mut decision = resumed_accepted(&resume, Some(0));
    let Some(invocation_response::Response::Accepted(accepted)) = decision.response.as_mut() else {
        panic!()
    };
    accepted.stream_mappings[0]
        .high_water
        .as_mut()
        .unwrap()
        .terminal = true;
    accepted.stream_mappings.push(output_mapping());
    accepted.terminal_cursor_stream_ids = vec![uuid(109)];
    send(&h.response_txs[0], decision).await;
    send(&h.response_txs[0], stream_result()).await;
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));
}

#[test]
#[test_timeout("10s")]
async fn output_disposal_lost_before_confirmation_is_reissued_after_resume() {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    session.input.dispose_output(9).await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, mut resumed_tail) = call(&mut h.calls).await else {
        panic!()
    };
    let mut decision = resumed_accepted(&resume, None);
    let Some(invocation_response::Response::Accepted(accepted)) = decision.response.as_mut() else {
        panic!()
    };
    accepted.stream_mappings.push(output_mapping());
    send(&h.response_txs[0], decision).await;
    let invocation_request::Request::StreamEnd(cancel) = input(resumed_tail.next().await.unwrap())
    else {
        panic!()
    };
    assert_eq!(cancel.direction(), StreamDirection::Output);
    assert_eq!(cancel.durable_stream_id, Some(uuid(109)));
    assert_eq!(cancel.epoch, 2);
    assert!(cancel.durable_offset.is_empty());
}

#[test]
#[test_timeout("10s")]
async fn terminal_input_high_water_releases_retention_and_replays_nothing() {
    let mut h = harness(2);
    let mut l = limits();
    l.retained_input_frames = 1;
    l.retained_input_bytes = 136;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, mut first_tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(vec![1]).await.unwrap();
    let _ = first_tail.next().await.unwrap();
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, mut resumed_tail) = call(&mut h.calls).await else {
        panic!()
    };
    let mut decision = resumed_accepted(&resume, Some(0));
    let Some(invocation_response::Response::Accepted(value)) = decision.response.as_mut() else {
        panic!()
    };
    value.stream_mappings[0]
        .high_water
        .as_mut()
        .unwrap()
        .terminal = true;
    send(&h.response_txs[0], decision).await;

    session.input.send_chunk(vec![2]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(30), resumed_tail.next())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn request_body_idle_failure_replays_in_order_until_its_terminal_is_persisted() {
    for high_water in [None, Some(0), Some(1)] {
        let mut h = harness(2);
        let mut session = h.start_session();
        let Call::Start(_, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[0], accepted(1, None)).await;
        let _ = event(&mut session).await;
        session
            .input
            .send_chunk(b"asymmetric".to_vec())
            .await
            .unwrap();
        let invocation_request::Request::InputItem(original) = input(tail.next().await.unwrap())
        else {
            panic!()
        };
        session.input.fail_idle_timeout().await.unwrap();
        let invocation_request::Request::StreamEnd(original_end) =
            input(tail.next().await.unwrap())
        else {
            panic!()
        };
        drop(h.response_txs.remove(0));
        let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        let mut decision = resumed_accepted(&resume, high_water);
        if high_water == Some(1) {
            let Some(invocation_response::Response::Accepted(accepted)) = &mut decision.response
            else {
                panic!()
            };
            accepted.stream_mappings[0]
                .high_water
                .as_mut()
                .unwrap()
                .terminal = true;
        }
        send(&h.response_txs[0], decision).await;
        if high_water.is_none() {
            let invocation_request::Request::InputItem(item) = input(tail.next().await.unwrap())
            else {
                panic!("lost buffered bytes")
            };
            assert_eq!(item.payload, original.payload);
            assert_eq!(item.sequence, 0);
            assert_eq!(item.epoch, 2);
            send(&h.response_txs[0], ack(0, 2)).await;
        }
        if high_water != Some(1) {
            let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
            else {
                panic!("lost idle terminal")
            };
            assert_eq!(end.outcome, original_end.outcome);
            assert_eq!(end.authored_by(), StreamTerminalAuthor::Host);
            assert_eq!(end.producer_sequence, 1);
            assert_eq!(end.epoch, 2);
            send(&h.response_txs[0], ack(1, 2)).await;
        }
        send(&h.response_txs[0], scalar_result()).await;
        let actual = event(&mut session).await;
        if let HttpSessionEvent::Error(error) = &actual {
            panic!("high_water={high_water:?}: {error:?}");
        }
        assert!(
            matches!(actual, HttpSessionEvent::Result(_)),
            "high_water={high_water:?}: {actual:?}"
        );
        send(&h.response_txs[0], finished()).await;
        assert!(matches!(
            event(&mut session).await,
            HttpSessionEvent::Finished(_)
        ));
        assert!(
            tail.next().await.is_none(),
            "persisted frames were replayed"
        );
        assert!(h.cleanups.try_recv().is_err());
    }
}

#[test]
#[test_timeout("10s")]
async fn disposal_control_bypasses_a_full_output_event_queue() {
    let mut h = harness(1);
    let mut l = limits();
    l.event_queue_frames = 1;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[0], output_item(0)).await;
    timeout(Duration::from_secs(1), async {
        while session.events.receiver.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    session.input.dispose_output(9).await.unwrap();
    let invocation_request::Request::StreamEnd(cancel) = input(
        timeout(Duration::from_secs(1), tail.next())
            .await
            .unwrap()
            .unwrap(),
    ) else {
        panic!()
    };
    assert_eq!(cancel.direction(), StreamDirection::Output);
}

#[test]
#[test_timeout("10s")]
async fn preacceptance_cancel_waits_for_decision_then_cleans_up_exactly_once() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    session.cancellation.cancel();
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    ));
    let _ = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
fn body_bytes_are_absent_from_session_trace_logs() {
    struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = logs.clone();
    // tracing-core's singleton-dispatch optimization uses the registering thread's
    // subscriber. A second dispatch prevents concurrent unsubscribed tests from
    // caching shared callsites as disabled for this capture subscriber.
    let _callsite_registry_anchor = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::level_filters::LevelFilter::OFF)
            .with_writer(std::io::sink)
            .finish(),
    );
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(writer.clone()))
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    fn shared_callsite_probe() {
        tracing::debug!("shared callsite probe");
    }
    std::thread::spawn(shared_callsite_probe).join().unwrap();
    shared_callsite_probe();
    assert!(
        String::from_utf8(logs.lock().unwrap().clone())
            .unwrap()
            .contains("shared callsite probe")
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut h = harness(1);
            let mut session =
                HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
            let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], accepted(1, None)).await;
            let _ = event(&mut session).await;
            session
                .input
                .send_chunk(b"private-request-sentinel".to_vec())
                .await
                .unwrap();
            assert!(matches!(
                input(tail.next().await.unwrap()),
                invocation_request::Request::InputItem(_)
            ));
            send(&h.response_txs[0], ack(0, 1)).await;
            session.input.dispose().await.unwrap();
            assert!(matches!(
                input(tail.next().await.unwrap()),
                invocation_request::Request::StreamEnd(_)
            ));
            send(&h.response_txs[0], ack(1, 1)).await;
            send(&h.response_txs[0], stream_result()).await;
            let _ = event(&mut session).await;
            send(
                &h.response_txs[0],
                output_bytes(0, b"private-response-sentinel", 1),
            )
            .await;
            let output = event(&mut session).await;
            tracing::debug!(?output, "HTTP body diagnostic probe");
            assert_eq!(event_bytes(output).unwrap(), b"private-response-sentinel");
            send(
                &h.response_txs[0],
                response(invocation_response::Response::StreamEnd(StreamEnd {
                    transport_stream_id: 9,
                    producer_sequence: 1,
                    direction: StreamDirection::Output as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(
                        StreamTerminal::Failed(StreamError::Trapped(
                            "value-node index out of range: 3".into(),
                        ))
                        .try_into()
                        .unwrap(),
                    ),
                    durable_stream_id: Some(uuid(109)),
                    durable_offset: offset(1),
                    epoch: 1,
                })),
            )
            .await;
            let HttpSessionEvent::StreamEnd(error) = event(&mut session).await else {
                panic!("expected the producer error to reach the HTTP adapter");
            };
            assert_eq!(
                StreamTerminal::try_from(error.outcome.unwrap()).unwrap(),
                StreamTerminal::Failed(StreamError::Trapped(
                    "value-node index out of range: 3".into()
                ))
            );
            let mut completion = failed();
            let Some(invocation_response::Response::Finished(finished)) = &mut completion.response
            else {
                panic!("expected a failed completion");
            };
            let Some(invocation_session_completion::Outcome::Failure(failure)) =
                &mut finished.outcome
            else {
                panic!("expected an invocation failure");
            };
            failure.code = "invalid-output".into();
            failure.message = "response producer trapped".into();
            send(&h.response_txs[0], completion).await;
            let HttpSessionEvent::Finished(finished) = event(&mut session).await else {
                panic!("expected the failed completion to reach the HTTP adapter");
            };
            let Some(invocation_session_completion::Outcome::Failure(failure)) = finished.outcome
            else {
                panic!("expected the original invocation failure");
            };
            assert_eq!(failure.message, "response producer trapped");

            let mut h = harness(1);
            let mut session = h.start_session();
            let _ = call(&mut h.calls).await;
            send(
                &h.response_txs[0],
                rejected(InvocationRejectionReason::InvalidAttachmentState),
            )
            .await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Error(HttpSessionError::Rejected)
            ));
        });
    let rendered = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(rendered.contains("HTTP session terminated"));
    assert!(rendered.contains("HTTP body diagnostic probe"));
    let diagnostic = rendered
        .lines()
        .find(|line| line.contains("HTTP response stream producer failed"))
        .expect("the producer error must be visible in server logs");
    assert!(diagnostic.contains("WARN"));
    assert!(diagnostic.contains("value-node index out of range: 3"));
    assert!(diagnostic.contains("transport_stream_id=9"));
    assert!(diagnostic.contains("http_invocation_session"));
    assert!(diagnostic.contains("private-final-key"));
    for (message, cause) in [
        (
            "HTTP invocation session was rejected",
            "InvalidAttachmentState",
        ),
        (
            "HTTP invocation session finished with failure",
            "response producer trapped",
        ),
    ] {
        let diagnostic = rendered
            .lines()
            .find(|line| line.contains(message))
            .expect("the invocation failure must be visible in server logs");
        assert!(diagnostic.contains("WARN"));
        assert!(diagnostic.contains(cause));
        assert!(diagnostic.contains("http_invocation_session"));
        assert!(diagnostic.contains("private-final-key"));
    }
    assert!(rendered.contains("code=invalid-output"));
    for sentinel in ["private-request-sentinel", "private-response-sentinel"] {
        assert!(
            !rendered.contains(sentinel),
            "body content leaked into trace logs"
        );
    }
}

#[test]
#[test_timeout("10s")]
async fn blocked_cleanup_does_not_delay_terminal_error_availability() {
    let mut h = harness_with_cleanup_permits(1, 0);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));
    session.cancellation.cancel();
    let _ = timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    ));
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_early_response_is_independent_of_request_eof() {
    let case = corpus_case("lifecycle-early-response");
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(vec![0x61]).await.unwrap();
    assert!(matches!(
        input(tail.next().await.unwrap()),
        invocation_request::Request::InputItem(_)
    ));
    session.input.dispose().await.unwrap();
    assert!(
        timeout(Duration::from_millis(20), tail.next())
            .await
            .is_err(),
        "early response disposal must wait for in-flight input ACKs"
    );
    send(&h.response_txs[0], ack(0, 1)).await;
    let invocation_request::Request::StreamEnd(cancel) = input(tail.next().await.unwrap()) else {
        panic!()
    };
    assert_eq!(cancel.producer_sequence, 1);
    assert_eq!(
        StreamTerminal::try_from(cancel.outcome.unwrap()).unwrap(),
        StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
    );
    send(&h.response_txs[0], ack(1, 1)).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_bytes(0, b"bc", 1)).await;
    let body = event_bytes(event(&mut session).await).unwrap();
    send(&h.response_txs[0], output_end(1, 1)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));

    assert_eq!(body, b"bc");
    assert_eq!(
        body,
        decode_hex(case["expect"]["body_hex"].as_str().unwrap())
    );
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn input_disposal_is_reissued_only_when_resume_high_water_is_not_terminal() {
    for terminal in [false, true] {
        let mut h = harness(2);
        let mut session =
            HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
        let Call::Start(_, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[0], accepted(1, None)).await;
        let _ = event(&mut session).await;
        session.input.send_chunk(vec![0x73]).await.unwrap();
        let _ = tail.next().await.unwrap();
        send(&h.response_txs[0], ack(0, 1)).await;
        session.input.dispose().await.unwrap();
        let _ = tail.next().await.unwrap();
        drop(h.response_txs.remove(0));
        let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        let mut acceptance = resumed_accepted(&resume, Some(0));
        let Some(invocation_response::Response::Accepted(accepted)) = &mut acceptance.response
        else {
            panic!()
        };
        accepted.stream_mappings[0]
            .high_water
            .as_mut()
            .unwrap()
            .terminal = terminal;
        send(&h.response_txs[0], acceptance).await;
        if terminal {
            assert!(
                timeout(Duration::from_millis(30), tail.next())
                    .await
                    .is_err()
            );
        } else {
            let invocation_request::Request::StreamEnd(cancel) = input(tail.next().await.unwrap())
            else {
                panic!()
            };
            assert_eq!(cancel.producer_sequence, 1);
            assert_eq!(cancel.epoch, 2);
            assert_eq!(
                StreamTerminal::try_from(cancel.outcome.unwrap()).unwrap(),
                StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
            );
        }
        session.cancellation.cancel();
    }
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_reattach_deduplicates_replayed_public_output() {
    let case = corpus_case("lifecycle-reattach-deduplicates");
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(7, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_bytes(0, b"b", 7)).await;
    let mut body = event_bytes(event(&mut session).await).unwrap();
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.expected_epoch, 7);
    assert_eq!(resume.cursors[0].last_observed_offset, Some(offset(0)));
    let mut decision = resumed_accepted(&resume, None);
    let Some(invocation_response::Response::Accepted(accepted)) = decision.response.as_mut() else {
        panic!()
    };
    accepted.stream_mappings.push(output_mapping());
    send(&h.response_txs[0], decision).await;
    send(&h.response_txs[0], stream_result()).await;
    // The executor's replay uses the supplied cursor exclusively: the already
    // observed logical frame remains in its producer log but is not retransmitted.
    send(&h.response_txs[0], output_bytes(1, b"c", 8)).await;
    body.extend(event_bytes(event(&mut session).await).unwrap());
    send(&h.response_txs[0], output_end(2, 8)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    send(
        &h.response_txs[0],
        response(invocation_response::Response::StreamEnd(StreamEnd {
            transport_stream_id: INPUT_STREAM_ID,
            producer_sequence: 0,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::ConsumerCancelled { details: None }
                    .try_into()
                    .unwrap(),
            ),
            durable_stream_id: Some(uuid(101)),
            durable_offset: offset(0),
            epoch: 8,
        })),
    )
    .await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::StreamEnd(_)
    ));
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Finished(_)
    ));

    assert_eq!(
        body,
        decode_hex(case["expect"]["body_hex"].as_str().unwrap())
    );
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn output_repeated_at_the_resume_cursor_is_a_protocol_error() {
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_bytes(0, b"b", 1)).await;
    assert_eq!(event_bytes(event(&mut session).await).unwrap(), b"b");
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.cursors[0].last_observed_offset, Some(offset(0)));
    let mut decision = resumed_accepted(&resume, None);
    let Some(invocation_response::Response::Accepted(accepted)) = decision.response.as_mut() else {
        panic!()
    };
    accepted.stream_mappings.push(output_mapping());
    send(&h.response_txs[0], decision).await;
    send(&h.response_txs[0], output_bytes(0, b"b", 2)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Protocol(_))
    ));
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_input_ack_lost_replays_actual_unacknowledged_request() {
    let case = corpus_case("lifecycle-input-ack-lost");
    assert_eq!(case["expect"]["reattachments"], 1);
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut first_tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(7, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(b"ab".to_vec()).await.unwrap();
    let invocation_request::Request::InputItem(first) = input(first_tail.next().await.unwrap())
    else {
        panic!()
    };
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, mut resumed_tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], resumed_accepted(&resume, None)).await;
    let invocation_request::Request::InputItem(replayed) =
        input(resumed_tail.next().await.unwrap())
    else {
        panic!()
    };
    assert_eq!(replayed.sequence, first.sequence);
    assert_eq!(replayed.payload, first.payload);
    assert_eq!(replayed.epoch, 8);
    session.input.send_chunk(b"c".to_vec()).await.unwrap();
    session.input.finish().await.unwrap();
    let invocation_request::Request::InputItem(next) = input(resumed_tail.next().await.unwrap())
    else {
        panic!()
    };
    assert_eq!(next.sequence, first.sequence + 1);
    assert!(matches!(
        input(resumed_tail.next().await.unwrap()),
        invocation_request::Request::StreamEnd(_)
    ));
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_output_backpressure_reserves_capacity_before_polling() {
    let case = corpus_case("lifecycle-output-backpressure");
    let frame_budget = case["input"]["frame_budget"].as_u64().unwrap() as usize;
    let chunks = case["input"]["producer_chunks_hex"]
        .as_array()
        .unwrap()
        .iter()
        .map(|chunk| decode_hex(chunk.as_str().unwrap()))
        .collect::<Vec<_>>();
    let (mut h, ready) = counting_harness();
    let mut l = limits();
    l.event_queue_frames = frame_budget;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    let baseline = ready.load(Ordering::SeqCst);
    for (sequence, chunk) in chunks.iter().enumerate() {
        send(&h.response_txs[0], output_bytes(sequence as u64, chunk, 1)).await;
    }
    timeout(Duration::from_secs(1), async {
        while ready.load(Ordering::SeqCst) < baseline + frame_budget {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        ready.load(Ordering::SeqCst),
        baseline + frame_budget,
        "the transport polled a frame without first reserving an event slot"
    );

    let mut body = Vec::new();
    for _ in 0..chunks.len() {
        body.extend(event_bytes(event(&mut session).await).unwrap());
    }
    assert_eq!(
        body,
        decode_hex(case["expect"]["body_hex"].as_str().unwrap())
    );
    assert_eq!(
        case["expect"]["maximum_buffered_bytes"].as_u64().unwrap(),
        chunks[..frame_budget].iter().map(Vec::len).sum::<usize>() as u64
    );
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_input_eof_is_not_invocation_cancellation() {
    let case = corpus_case("lifecycle-input-eof-not-cancellation");
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));

    session.input.finish().await.unwrap();
    let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap()) else {
        panic!("input EOF was not forwarded")
    };
    assert_eq!(end.producer_sequence, 0);
    send(&h.response_txs[0], ack(0, 1)).await;
    send(&h.response_txs[0], scalar_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    send(&h.response_txs[0], finished()).await;
    let terminal = event(&mut session).await;
    assert!(
        matches!(terminal, HttpSessionEvent::Finished(_)),
        "unexpected terminal event: {terminal:?}"
    );

    assert_eq!(case["expect"]["invocations"], 1);
    assert_eq!(case["expect"]["invocation_cancellations"], 0);
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
fn request_body_idle_timeout_fails_only_the_input_stream() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            for send_prefix in [false, true] {
                let mut h = harness(1);
                let l = HttpSessionLimits {
                    retained_input_bytes: 136,
                    retained_input_frames: 1,
                    ..limits()
                };
                let mut session =
                    HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
                let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                    panic!()
                };
                send(&h.response_txs[0], accepted(1, None)).await;
                let _ = event(&mut session).await;
                let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
                let done = Arc::new(AtomicBool::new(false));
                let mut upload = crate::custom_api::raw_handler::start_upload(
                    poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                    session.input.clone(),
                    session.cancellation.clone(),
                    done.clone(),
                    Duration::from_secs(1),
                    crate::custom_api::http_envelope::HttpVersion::Http2,
                );
                if send_prefix {
                    tx.send(Ok(bytes::Bytes::from_static(b"a"))).await.unwrap();
                    assert!(matches!(
                        input(tail.next().await.unwrap()),
                        invocation_request::Request::InputItem(_)
                    ));
                    send(&h.response_txs[0], ack(0, 1)).await;
                }
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_millis(800)).await;
                // An empty transport chunk does not buy the client another idle interval.
                tx.send(Ok(bytes::Bytes::new())).await.unwrap();
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_millis(400)).await;
                let expiry = tokio::time::Instant::now();
                upload.delivery_stopped().await;
                assert_eq!(
                    tokio::time::Instant::now(),
                    expiry,
                    "empty chunks extended the idle interval"
                );
                tokio::task::yield_now().await;
                assert!(
                    tx.is_closed(),
                    "an HTTP/2 upload kept polling the request body after the idle timeout"
                );
                let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
                else {
                    panic!("missing input failure")
                };
                assert_eq!(end.direction(), StreamDirection::Input);
                assert_eq!(end.authored_by(), StreamTerminalAuthor::Host);
                assert_eq!(end.producer_sequence, u64::from(send_prefix));
                assert_eq!(
                    StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                    StreamTerminal::Failed(StreamError::Interrupted(
                        "HTTP request body idle timeout".into()
                    ))
                );
                send(&h.response_txs[0], ack(u64::from(send_prefix), 1)).await;
                assert!(!done.load(Ordering::Acquire));
                assert!(!session.cancellation.token.is_cancelled());
                assert!(h.cleanups.try_recv().is_err());
                send(&h.response_txs[0], scalar_result()).await;
                assert!(matches!(
                    event(&mut session).await,
                    HttpSessionEvent::Result(_)
                ));
                send(&h.response_txs[0], finished()).await;
                assert!(matches!(
                    event(&mut session).await,
                    HttpSessionEvent::Finished(_)
                ));
                assert!(
                    tail.next().await.is_none(),
                    "idle expiry must not send further frames"
                );
                assert!(h.cleanups.try_recv().is_err());
            }
        });
}

#[test]
#[test_timeout("10s")]
fn unread_request_body_bounds_only_the_wait_for_acceptance() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            const IDLE: Duration = Duration::from_secs(1);
            let idle = IDLE;
            async fn receive(
                session: &mut HttpSession,
                body_rx: mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>,
                upload: &mut Option<crate::custom_api::raw_handler::Upload>,
                has_request_body: bool,
            ) -> Result<(), crate::custom_api::error::RequestHandlerError> {
                crate::custom_api::raw_handler::receive_response_head(
                    session,
                    poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(
                        body_rx,
                    )),
                    upload,
                    Arc::new(AtomicBool::new(false)),
                    IDLE,
                    has_request_body,
                    crate::custom_api::http_envelope::HttpVersion::Http1,
                    &mut None,
                )
                .await
                .map(|_| ())
            }

            // An incomplete body that is never polled, and no acceptance.
            let h = harness(1);
            let mut session = h.start_session();
            let (tx, rx) = mpsc::channel(1);
            tx.send(Ok(bytes::Bytes::from_static(b"x"))).await.unwrap();
            let started = tokio::time::Instant::now();
            let result = timeout(
                Duration::from_secs(30),
                receive(&mut session, rx, &mut None, true),
            )
            .await
            .expect("the acceptance wait of an unread body is unbounded");
            assert!(matches!(
                result,
                Err(crate::custom_api::error::RequestHandlerError::RawAcceptanceTimeout)
            ));
            assert_eq!(started.elapsed(), idle);

            // A bodyless request keeps waiting for acceptance.
            let h = harness(1);
            let mut session = h.start_session();
            let (_tx, rx) = mpsc::channel(1);
            assert!(
                timeout(idle * 10, receive(&mut session, rx, &mut None, false))
                    .await
                    .is_err()
            );

            // After acceptance the response head may take longer than the bound.
            let h = harness(1);
            let mut session = h.start_session();
            let (_tx, rx) = mpsc::channel(1);
            send(&h.response_txs[0], accepted(1, None)).await;
            let response_tx = h.response_txs[0].clone();
            tokio::spawn(async move {
                tokio::time::sleep(idle * 5).await;
                send(&response_tx, scalar_result()).await;
            });
            let mut upload = None;
            receive(&mut session, rx, &mut upload, true)
                .await
                .expect("an accepted handler was bounded by the acceptance wait");
            assert!(upload.is_some());

            // Dropping the unread input after acceptance does not bring the bound back.
            let h = harness(1);
            let mut session = h.start_session();
            let (_tx, rx) = mpsc::channel(1);
            send(&h.response_txs[0], accepted(1, None)).await;
            send(
                &h.response_txs[0],
                response(invocation_response::Response::StreamEnd(StreamEnd {
                    transport_stream_id: INPUT_STREAM_ID,
                    producer_sequence: 0,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(
                        StreamTerminal::ConsumerCancelled { details: None }
                            .try_into()
                            .unwrap(),
                    ),
                    durable_stream_id: Some(uuid(101)),
                    durable_offset: offset(0),
                    epoch: 1,
                })),
            )
            .await;
            let response_tx = h.response_txs[0].clone();
            tokio::spawn(async move {
                tokio::time::sleep(idle * 5).await;
                send(&response_tx, scalar_result()).await;
            });
            let mut upload = None;
            receive(&mut session, rx, &mut upload, true)
                .await
                .expect("dropping the input brought back the acceptance bound");
        });
}

#[test]
#[test_timeout("10s")]
fn guest_input_disposal_stops_the_upload_without_a_late_idle_failure() {
    use crate::custom_api::http_envelope::HttpVersion;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            for version in [HttpVersion::Http2, HttpVersion::Http1] {
                let mut h = harness(1);
                let mut session = h.start_session();
                let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                    panic!()
                };
                send(&h.response_txs[0], accepted(1, None)).await;
                send(
                    &h.response_txs[0],
                    response(invocation_response::Response::StreamEnd(StreamEnd {
                        transport_stream_id: INPUT_STREAM_ID,
                        producer_sequence: 0,
                        direction: StreamDirection::Input as i32,
                        authored_by: StreamTerminalAuthor::Guest as i32,
                        outcome: Some(
                            StreamTerminal::ConsumerCancelled { details: None }
                                .try_into()
                                .unwrap(),
                        ),
                        durable_stream_id: Some(uuid(101)),
                        durable_offset: offset(0),
                        epoch: 1,
                    })),
                )
                .await;
                send(&h.response_txs[0], scalar_result()).await;
                let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
                let done = Arc::new(AtomicBool::new(false));
                let mut upload = None;
                crate::custom_api::raw_handler::receive_response_head(
                    &mut session,
                    poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                    &mut upload,
                    done.clone(),
                    Duration::from_secs(1),
                    true,
                    version,
                    &mut None,
                )
                .await
                .unwrap();
                if version == HttpVersion::Http2 {
                    assert!(
                        tx.is_closed(),
                        "a stopped HTTP/2 upload kept polling the request body"
                    );
                } else {
                    // The rest of an HTTP/1 body is read and discarded, so a disconnect is seen.
                    for _ in 0..2 {
                        tx.send(Ok(bytes::Bytes::from_static(b"late")))
                            .await
                            .unwrap();
                    }
                }
                tokio::time::advance(Duration::from_secs(10)).await;
                send(&h.response_txs[0], finished()).await;
                assert!(matches!(
                    event(&mut session).await,
                    HttpSessionEvent::Finished(_)
                ));
                assert!(
                    tail.next().await.is_none(),
                    "a stopped upload sent late input"
                );
                assert!(!done.load(Ordering::Acquire));
                assert!(!session.cancellation.token.is_cancelled());
                assert!(h.cleanups.try_recv().is_err());
                if version == HttpVersion::Http1 {
                    tx.send(Err(std::io::Error::other("client disconnected")))
                        .await
                        .unwrap();
                    timeout(
                        Duration::from_secs(1),
                        session.cancellation.token.cancelled(),
                    )
                    .await
                    .expect("a read failure after disposal did not cancel the session");
                }
            }
        });
}

#[test]
#[test_timeout("30s")]
async fn disconnect_cancels_the_session_after_the_upload_stops() {
    use crate::custom_api::http_envelope::HttpVersion;
    use tokio::io::AsyncWriteExt;

    enum Client {
        Http1(tokio::net::TcpStream),
        Http2 {
            body: h2::SendStream<bytes::Bytes>,
            _client: h2::client::SendRequest<bytes::Bytes>,
            _response: h2::client::ResponseFuture,
            _connection: tokio_util::task::AbortOnDropHandle<Result<(), h2::Error>>,
        },
    }

    for (version, idle_failure) in [
        (HttpVersion::Http1, false),
        (HttpVersion::Http1, true),
        (HttpVersion::Http2, false),
        (HttpVersion::Http2, true),
    ] {
        let mut h = harness(1);
        let session = h.start_session();
        let cancellation = session.cancellation.clone();
        let Call::Start(_, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[0], accepted(1, None)).await;
        let idle = if idle_failure {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(60)
        };
        let (head_tx, head_rx) = tokio::sync::oneshot::channel();
        let session = Arc::new(Mutex::new(Some((session, head_tx))));
        let endpoint = poem::endpoint::make({
            move |mut request: poem::Request| {
                let session = session.clone();
                async move {
                    let (mut session, head_tx) = session.lock().await.take().unwrap();
                    let _guard = session.drop_guard();
                    let mut upload = None;
                    let head = crate::custom_api::raw_handler::receive_response_head(
                        &mut session,
                        request.take_body(),
                        &mut upload,
                        Arc::new(AtomicBool::new(false)),
                        idle,
                        true,
                        version,
                        &mut None,
                    )
                    .await;
                    let _ = head_tx.send(head.map(|_| ()));
                    // The response body would keep the session and the upload alive.
                    std::future::pending::<()>().await;
                    poem::Response::default()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = poem::listener::TcpAcceptor::from_tokio(listener).unwrap();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            golem_service_base::http_server::run(acceptor, endpoint, Default::default()),
        ));
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut client = if version == HttpVersion::Http1 {
            socket
                .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\nx")
                .await
                .unwrap();
            Client::Http1(socket)
        } else {
            let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
            let connection = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
            let request = http::Request::builder()
                .method("POST")
                .uri(format!("http://{address}/"))
                .body(())
                .unwrap();
            let (response, mut body) = client.send_request(request, false).unwrap();
            body.send_data(bytes::Bytes::from_static(b"x"), false)
                .unwrap();
            Client::Http2 {
                body,
                _client: client,
                _response: response,
                _connection: connection,
            }
        };
        assert!(matches!(
            input(tail.next().await.unwrap()),
            invocation_request::Request::InputItem(_)
        ));
        send(&h.response_txs[0], ack(0, 1)).await;
        if idle_failure {
            let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
            else {
                panic!("missing input failure")
            };
            assert_eq!(end.authored_by(), StreamTerminalAuthor::Host);
        } else {
            send(
                &h.response_txs[0],
                response(invocation_response::Response::StreamEnd(StreamEnd {
                    transport_stream_id: INPUT_STREAM_ID,
                    producer_sequence: 1,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(
                        StreamTerminal::ConsumerCancelled { details: None }
                            .try_into()
                            .unwrap(),
                    ),
                    durable_stream_id: Some(uuid(101)),
                    durable_offset: offset(1),
                    epoch: 1,
                })),
            )
            .await;
            send(&h.response_txs[0], stream_result()).await;
            head_rx.await.unwrap().expect("the response head failed");
        }
        // A client that is still connected keeps its session; its late bytes are discarded.
        match &mut client {
            Client::Http1(socket) => socket.write_all(b"late").await.unwrap(),
            Client::Http2 { body, .. } => body
                .send_data(bytes::Bytes::from_static(b"late"), false)
                .unwrap(),
        }
        assert!(
            timeout(Duration::from_millis(300), tail.next())
                .await
                .is_err(),
            "a stopped upload delivered late bytes"
        );
        assert!(!cancellation.token.is_cancelled());
        drop(client);
        timeout(Duration::from_secs(5), cancellation.token.cancelled())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "a disconnected {version:?} client kept its session after the upload stopped"
                )
            });
    }
}

#[test]
#[test_timeout("10s")]
fn steady_upload_and_long_response_are_not_bounded_by_session_duration() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let mut h = harness(1);
            let mut session = h.start_session();
            let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], accepted(1, None)).await;
            let _ = event(&mut session).await;
            send(&h.response_txs[0], stream_result()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Result(_)
            ));
            let mut response_bytes = Vec::new();
            let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
            let done = Arc::new(AtomicBool::new(false));
            let mut upload = crate::custom_api::raw_handler::start_upload(
                poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                session.input.clone(),
                session.cancellation.clone(),
                done.clone(),
                Duration::from_secs(60),
                crate::custom_api::http_envelope::HttpVersion::Http1,
            );
            for sequence in 0..7 {
                tokio::time::advance(Duration::from_secs(48)).await;
                tx.send(Ok(bytes::Bytes::from(vec![sequence as u8])))
                    .await
                    .unwrap();
                let invocation_request::Request::InputItem(item) =
                    input(tail.next().await.unwrap())
                else {
                    panic!("steady upload failed")
                };
                assert_eq!(item.sequence, sequence);
                let input_stream_item::Payload::Value(value) = item.payload.unwrap() else {
                    panic!()
                };
                assert_eq!(
                    value,
                    SchemaValue {
                        value: Some(schema_value::Value::ListValue(ListValue {
                            elements: vec![SchemaValue {
                                value: Some(schema_value::Value::U8Value(sequence as u32)),
                            }]
                        })),
                    }
                );
                send(&h.response_txs[0], ack(sequence, 1)).await;
                send(
                    &h.response_txs[0],
                    output_bytes(sequence, &[sequence as u8], 1),
                )
                .await;
                response_bytes.extend(event_bytes(event(&mut session).await).unwrap());
            }
            drop(tx);
            upload.delivery_stopped().await;
            let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
            else {
                panic!("missing EOF")
            };
            assert_eq!(end.producer_sequence, 7);
            assert_eq!(
                StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                StreamTerminal::Finished
            );
            send(&h.response_txs[0], ack(7, 1)).await;
            assert!(done.load(Ordering::Acquire));
            tokio::time::advance(Duration::from_secs(360)).await;
            send(&h.response_txs[0], output_bytes(7, b"last", 1)).await;
            response_bytes.extend(event_bytes(event(&mut session).await).unwrap());
            assert_eq!(response_bytes, b"\0\x01\x02\x03\x04\x05\x06last");
            send(&h.response_txs[0], output_end(8, 1)).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::StreamEnd(_)
            ));
            send(&h.response_txs[0], finished()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Finished(_)
            ));
            assert!(tail.next().await.is_none(), "late input terminal after EOF");
            assert!(!session.cancellation.token.is_cancelled());
            assert!(h.cleanups.try_recv().is_err());
        });
}

#[test]
#[test_timeout("10s")]
fn invocation_backpressure_is_not_request_body_idle_time() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let mut h = harness(1);
            let mut session = HttpSession::start_with_transport(
                start(),
                h.transport.clone(),
                HttpSessionLimits {
                    retained_input_bytes: 136,
                    retained_input_frames: 1,
                    ..limits()
                },
            )
            .unwrap();
            let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], accepted(1, None)).await;
            let _ = event(&mut session).await;
            let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
            let done = Arc::new(AtomicBool::new(false));
            let mut upload = crate::custom_api::raw_handler::start_upload(
                poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                session.input.clone(),
                session.cancellation.clone(),
                done.clone(),
                Duration::from_secs(1),
                crate::custom_api::http_envelope::HttpVersion::Http2,
            );
            tx.send(Ok(bytes::Bytes::from_static(b"ab"))).await.unwrap();
            assert!(matches!(
                input(tail.next().await.unwrap()),
                invocation_request::Request::InputItem(_)
            ));
            tokio::time::advance(Duration::from_secs(3)).await;
            send(&h.response_txs[0], ack(0, 1)).await;
            let invocation_request::Request::InputItem(item) = input(tail.next().await.unwrap())
            else {
                panic!("backpressure expired the upload")
            };
            assert_eq!(item.sequence, 1);
            send(&h.response_txs[0], ack(1, 1)).await;
            drop(tx);
            upload.delivery_stopped().await;
            let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
            else {
                panic!("missing EOF")
            };
            assert_eq!(
                StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                StreamTerminal::Finished
            );
            send(&h.response_txs[0], ack(2, 1)).await;
            assert!(done.load(Ordering::Acquire));
            send(&h.response_txs[0], scalar_result()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Result(_)
            ));
            send(&h.response_txs[0], finished()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Finished(_)
            ));
        });
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_disconnect_active_compute_cancels_once_and_releases_blocked_input() {
    let case = corpus_case("lifecycle-disconnect-active-compute");
    let mut h = harness(1);
    let mut l = limits();
    l.retained_input_frames = 1;
    l.retained_input_bytes = 136;
    l.event_queue_frames = 1;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    session.input.send_chunk(vec![1]).await.unwrap();
    let _ = tail.next().await.unwrap();
    send(&h.response_txs[0], stream_result()).await;

    let mut blocked_input = tokio::spawn({
        let input = session.input.clone();
        async move { input.send_chunk(vec![2]).await }
    });
    assert!(
        timeout(Duration::from_millis(30), &mut blocked_input)
            .await
            .is_err()
    );
    send(&h.response_txs[0], output_item(0)).await;
    session.cancellation.cancel();
    session.cancellation.cancel();

    let mut cancelled_roles = Vec::new();
    for expected in [StreamDirection::Output, StreamDirection::Input] {
        let request = timeout(Duration::from_secs(1), tail.next())
            .await
            .unwrap()
            .unwrap();
        let invocation_request::Request::StreamEnd(cancel) = input(request) else {
            panic!("disconnect must cancel both stream directions");
        };
        assert_eq!(cancel.epoch, 1);
        assert_eq!(cancel.direction(), expected);
        let terminal = StreamTerminal::try_from(cancel.outcome.clone().unwrap()).unwrap();
        if expected == StreamDirection::Output {
            assert_eq!(
                terminal,
                StreamTerminal::ConsumerCancelled { details: None }
            );
            assert!(
                timeout(Duration::from_millis(20), tail.next())
                    .await
                    .is_err(),
                "input cancellation must wait for the in-flight ACK"
            );
            send(&h.response_txs[0], ack(0, 1)).await;
        } else {
            assert_eq!(
                terminal,
                StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
            );
            assert_eq!(cancel.producer_sequence, 1);
        }
        cancelled_roles.push(cancel.direction());
    }
    assert!(cancelled_roles.contains(&StreamDirection::Input));
    assert!(cancelled_roles.contains(&StreamDirection::Output));

    let result = timeout(Duration::from_secs(1), blocked_input)
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.is_err(),
        "a blocked request-body producer retained its credit"
    );
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    assert_eq!(case["expect"]["invocations"], 1);
    assert_eq!(case["expect"]["invocation_cancellations"], 1);
    assert_eq!(
        case["expect"]["cancelled_streams"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
#[test_timeout("10s")]
async fn dropping_response_owner_sends_cancellation_before_closing_transport() {
    for _ in 0..16 {
        let mut h = harness(1);
        let mut limits = limits();
        limits.cleanup_timeout = Duration::from_secs(1);
        let mut session =
            HttpSession::start_with_transport(start(), h.transport.clone(), limits).unwrap();
        let Call::Start(_, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[0], accepted(1, None)).await;
        let _ = event(&mut session).await;
        send(&h.response_txs[0], stream_result()).await;
        let _ = event(&mut session).await;
        let guard = session.drop_guard();
        drop(session);
        drop(guard);

        let mut roles = Vec::new();
        for _ in 0..2 {
            let request = timeout(Duration::from_secs(1), tail.next())
                .await
                .expect("cancellation must not wait for the cleanup deadline")
                .expect("owner drop must send cancellations before closing transport");
            let invocation_request::Request::StreamEnd(cancel) = input(request) else {
                panic!("expected stream cancellation")
            };
            assert_eq!(cancel.epoch, 1);
            let expected = if cancel.direction() == StreamDirection::Input {
                StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
            } else {
                StreamTerminal::ConsumerCancelled { details: None }
            };
            assert_eq!(
                StreamTerminal::try_from(cancel.outcome.clone().unwrap()).unwrap(),
                expected
            );
            roles.push(cancel.direction());
        }
        assert!(roles.contains(&StreamDirection::Input));
        assert!(roles.contains(&StreamDirection::Output));
        send(&h.response_txs[0], ack(0, 1)).await;
        send(&h.response_txs[0], producer_cancel(0)).await;
        send(&h.response_txs[0], finished()).await;
        assert!(
            timeout(Duration::from_millis(150), h.cleanups.recv())
                .await
                .is_err()
        );
    }
}

#[test]
#[test_timeout("10s")]
async fn dropping_owner_before_acceptance_cancels_late_output_mapping() {
    let mut h = harness(1);
    let mut limits = limits();
    limits.cleanup_timeout = Duration::from_secs(1);
    let session = HttpSession::start_with_transport(start(), h.transport.clone(), limits).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    let guard = session.drop_guard();
    drop(session);
    drop(guard);
    send(&h.response_txs[0], accepted(1, None)).await;
    let request = timeout(Duration::from_secs(1), tail.next())
        .await
        .unwrap()
        .unwrap();
    let invocation_request::Request::StreamEnd(cancel) = input(request) else {
        panic!("expected input cancellation")
    };
    assert_eq!(cancel.direction(), StreamDirection::Input);
    assert_eq!(
        StreamTerminal::try_from(cancel.outcome.unwrap()).unwrap(),
        StreamTerminal::Failed(StreamError::Interrupted("HTTP input disposed".into()))
    );
    send(&h.response_txs[0], ack(0, 1)).await;
    send(&h.response_txs[0], stream_result()).await;
    let request = timeout(Duration::from_secs(1), tail.next())
        .await
        .unwrap()
        .unwrap();
    let invocation_request::Request::StreamEnd(cancel) = input(request) else {
        panic!("expected output cancellation")
    };
    assert_eq!(cancel.direction(), StreamDirection::Output);
    assert_eq!(
        StreamTerminal::try_from(cancel.outcome.unwrap()).unwrap(),
        StreamTerminal::ConsumerCancelled { details: None }
    );
    send(&h.response_txs[0], producer_cancel(0)).await;
    send(&h.response_txs[0], finished()).await;
    assert!(
        timeout(Duration::from_millis(150), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn disconnect_finished_during_drain_skips_fallback_cleanup() {
    let mut h = harness(1);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    session.cancellation.cancel();
    for _ in 0..2 {
        assert!(matches!(
            input(tail.next().await.unwrap()),
            invocation_request::Request::StreamEnd(_)
        ));
    }
    send(&h.response_txs[0], ack(0, 1)).await;
    send(&h.response_txs[0], producer_cancel(0)).await;
    send(&h.response_txs[0], finished()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Cancelled)
    ));
    assert!(
        timeout(Duration::from_millis(150), h.cleanups.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_epoch_loss_fails_without_reinvocation() {
    let case = corpus_case("lifecycle-epoch-loss-no-reinvoke");
    let mut h = harness(2);
    let mut session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(7, None)).await;
    let _ = event(&mut session).await;
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, _) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(
        resume.expected_epoch,
        case["input"]["epoch"].as_u64().unwrap()
    );
    send(&h.response_txs[0], accepted(9, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::Protocol(_))
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(case["expect"]["invocations"], 1);
    assert_eq!(case["expect"]["replacement_invocations"], 0);
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_executor_loss_after_output_fails_without_second_start() {
    let case = corpus_case("lifecycle-executor-loss-after-head");
    let mut h = harness(2);
    let mut l = limits();
    l.max_resume_attempts = 1;
    let mut session = HttpSession::start_with_transport(start(), h.transport.clone(), l).unwrap();
    let _ = call(&mut h.calls).await;
    send(&h.response_txs[0], accepted(1, None)).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    let _ = event(&mut session).await;
    send(&h.response_txs[0], output_bytes(0, b"a", 1)).await;
    assert_eq!(event_bytes(event(&mut session).await).unwrap(), b"a");
    drop(h.response_txs.remove(0));
    let Call::Resume(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    drop(h.response_txs.remove(0));
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Error(HttpSessionError::ResumeExhausted)
    ));
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(case["expect"]["invocations"], 1);
    assert_eq!(case["expect"]["replacement_invocations"], 0);
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn lifecycle_serving_owner_drop_releases_resources_without_second_start() {
    let case = corpus_case("lifecycle-serving-process-loss");
    let mut h = harness(1);
    let session =
        HttpSession::start_with_transport(start(), h.transport.clone(), limits()).unwrap();
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    drop(session.events);
    timeout(Duration::from_secs(1), h.cleanups.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(case["expect"]["replacement_invocations"], 0);
    assert!(
        timeout(Duration::from_millis(30), h.calls.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(30), h.cleanups.recv())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
fn idle_failure_waits_for_input_credits_without_stopping_output() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let mut h = harness(1);
            let mut session = HttpSession::start_with_transport(
                start(),
                h.transport.clone(),
                HttpSessionLimits {
                    retained_input_bytes: 136,
                    retained_input_frames: 1,
                    ..limits()
                },
            )
            .unwrap();
            let Call::Start(_, mut tail) = call(&mut h.calls).await else {
                panic!()
            };
            send(&h.response_txs[0], accepted(1, None)).await;
            let _ = event(&mut session).await;
            let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
            let done = Arc::new(AtomicBool::new(false));
            let mut upload = crate::custom_api::raw_handler::start_upload(
                poem::Body::from_bytes_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                session.input.clone(),
                session.cancellation.clone(),
                done.clone(),
                Duration::from_secs(1),
                crate::custom_api::http_envelope::HttpVersion::Http2,
            );
            tx.send(Ok(bytes::Bytes::from_static(b"a"))).await.unwrap();
            assert!(matches!(
                input(tail.next().await.unwrap()),
                invocation_request::Request::InputItem(_)
            ));
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(2)).await;
            tokio::task::yield_now().await;
            assert!(
                timeout(Duration::from_millis(30), tail.next())
                    .await
                    .is_err(),
                "terminal must retain its own input credit"
            );
            send(&h.response_txs[0], stream_result()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Result(_)
            ));
            send(&h.response_txs[0], output_bytes(0, b"before", 1)).await;
            assert_eq!(event_bytes(event(&mut session).await).unwrap(), b"before");
            assert!(!session.cancellation.token.is_cancelled());
            send(&h.response_txs[0], ack(0, 1)).await;
            upload.delivery_stopped().await;
            let invocation_request::Request::StreamEnd(end) = input(tail.next().await.unwrap())
            else {
                panic!()
            };
            assert_eq!(end.producer_sequence, 1);
            assert_eq!(end.authored_by(), StreamTerminalAuthor::Host);
            assert!(matches!(
                StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                StreamTerminal::Failed(StreamError::Interrupted(_))
            ));
            send(&h.response_txs[0], ack(1, 1)).await;
            send(&h.response_txs[0], output_bytes(1, b"after", 1)).await;
            assert_eq!(event_bytes(event(&mut session).await).unwrap(), b"after");
            send(&h.response_txs[0], output_end(2, 1)).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::StreamEnd(_)
            ));
            send(&h.response_txs[0], finished()).await;
            assert!(matches!(
                event(&mut session).await,
                HttpSessionEvent::Finished(_)
            ));
            assert!(!done.load(Ordering::Acquire));
            assert!(h.cleanups.try_recv().is_err());
            drop(tx);
        });
}

/// Only a first executor end that finished the session finishes the cleanup authority. A refused
/// read that ends the authority first stays the end, also after a later finish. A Resume refused
/// on an unreadable oplog suspends the right; an acceptance reopens only a suspended right, never
/// an ended one.
#[test]
fn the_first_executor_end_decides_whether_the_session_finished() {
    use super::progress::{CleanupPhase, CleanupSignal, ExecutorEnd};

    let open = CleanupAuthority::default();
    assert!(!open.finished());
    assert!(open.grants_cleanup());

    let finished = CleanupAuthority::default();
    finished.signal(CleanupSignal::End(ExecutorEnd::Finished));
    assert!(finished.finished());

    let refused = CleanupAuthority::default();
    refused.signal(CleanupSignal::End(ExecutorEnd::ReadRefused));
    refused.signal(CleanupSignal::End(ExecutorEnd::Finished));
    assert!(!refused.finished());

    let suspended = CleanupAuthority::default();
    suspended.signal(CleanupSignal::ReadRefusal);
    assert!(!suspended.grants_cleanup());
    suspended.signal(CleanupSignal::Accepted);
    assert!(suspended.grants_cleanup());

    let ended_while_suspended = CleanupAuthority::default();
    ended_while_suspended.signal(CleanupSignal::ReadRefusal);
    ended_while_suspended.signal(CleanupSignal::End(ExecutorEnd::Finished));
    assert!(ended_while_suspended.finished());

    for end in [ExecutorEnd::Finished, ExecutorEnd::ReadRefused] {
        for signal in [
            CleanupSignal::Accepted,
            CleanupSignal::ReadRefusal,
            CleanupSignal::End(ExecutorEnd::Finished),
            CleanupSignal::End(ExecutorEnd::ReadRefused),
        ] {
            assert_eq!(
                CleanupPhase::Ended(end).next(signal),
                CleanupPhase::Ended(end),
                "{end:?} after {signal:?}"
            );
        }
    }
}
