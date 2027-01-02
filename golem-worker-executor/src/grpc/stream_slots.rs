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

//! Transport conversion for the Worker's domain stream-slot operations.

use super::{
    AgentInvocation, Arc, AuthCtx, CanStartWorker, DurableStreamRemoteError, HasAll, HasConfig,
    InvocationFreshnessDisposition, OwnedAgentId, UsesAllDeps, Worker, WorkerCtx,
    WorkerExecutorImpl, from_proto_invocation_context, golem, stream_slots,
};
use crate::worker;
use golem_api_grpc::proto::golem::workerexecutor::v1 as proto;
use golem_common::model::InvocationId;
use golem_common::model::durable_stream::{StreamOffset, StreamSessionExpiryPolicy};
use golem_schema::proto::golem::common::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;

impl From<worker::CreateStreamSessionResult> for proto::CreateStreamSessionSuccess {
    fn from(result: worker::CreateStreamSessionResult) -> Self {
        Self {
            session: result.session,
            replayed: result.replayed,
            component_revision: result.component_revision.map(Into::into),
            invocation_key: Some(result.invocation_key.into()),
            expiry_policy: Some(expiry_policy_to_proto(result.expiry_policy)),
            expiry_deadline_millis: result.expiry_deadline_millis,
        }
    }
}

fn expiry_policy_to_proto(value: StreamSessionExpiryPolicy) -> proto::StreamSessionExpiryPolicy {
    use proto::stream_session_expiry_policy::Kind;
    proto::StreamSessionExpiryPolicy {
        kind: Some(match value {
            StreamSessionExpiryPolicy::None => Kind::None(Empty {}),
            StreamSessionExpiryPolicy::Sliding { ttl_seconds } => Kind::TtlSeconds(ttl_seconds),
            StreamSessionExpiryPolicy::Absolute { expires_at_millis } => {
                Kind::ExpiresAtMillis(expires_at_millis)
            }
        }),
    }
}

pub(crate) fn expiry_policy_from_proto(
    value: Option<proto::StreamSessionExpiryPolicy>,
) -> Result<StreamSessionExpiryPolicy, WorkerExecutorError> {
    use proto::stream_session_expiry_policy::Kind;
    match value.and_then(|value| value.kind) {
        None | Some(Kind::None(_)) => Ok(StreamSessionExpiryPolicy::None),
        Some(Kind::TtlSeconds(ttl_seconds)) => {
            Ok(StreamSessionExpiryPolicy::Sliding { ttl_seconds })
        }
        Some(Kind::ExpiresAtMillis(expires_at_millis)) => {
            Ok(StreamSessionExpiryPolicy::Absolute { expires_at_millis })
        }
    }
}

impl TryFrom<proto::ReadStreamSlotRequest> for worker::ReadStreamSlotRequest {
    type Error = WorkerExecutorError;

    fn try_from(request: proto::ReadStreamSlotRequest) -> Result<Self, Self::Error> {
        let from_offset = if request.from_offset.is_empty() {
            None
        } else {
            let bytes = request.from_offset.as_slice().try_into().map_err(|_| {
                WorkerExecutorError::invalid_request("offset must contain 24 bytes")
            })?;
            Some(
                StreamOffset::from_bytes(bytes)
                    .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?,
            )
        };
        let admission = match proto::StreamSlotReadAdmission::try_from(request.admission) {
            Ok(proto::StreamSlotReadAdmission::TouchingOriginGet) => {
                worker::StreamSlotReadAdmission::TouchingOriginGet(
                    request
                        .invocation_key
                        .ok_or_else(|| {
                            WorkerExecutorError::invalid_request(
                                "a touching stream read requires an invocation key",
                            )
                        })?
                        .into(),
                )
            }
            Ok(proto::StreamSlotReadAdmission::Head) if request.invocation_key.is_none() => {
                worker::StreamSlotReadAdmission::Head
            }
            Ok(proto::StreamSlotReadAdmission::WaitReady) => {
                worker::StreamSlotReadAdmission::WaitReady(request.invocation_key.map(Into::into))
            }
            Ok(proto::StreamSlotReadAdmission::Continuation) => {
                worker::StreamSlotReadAdmission::Continuation(
                    request
                        .invocation_key
                        .ok_or_else(|| {
                            WorkerExecutorError::invalid_request(
                                "stream read continuation requires an invocation key",
                            )
                        })?
                        .into(),
                )
            }
            Ok(proto::StreamSlotReadAdmission::Invocation)
                if request.session.is_empty() && request.route_scope.is_empty() =>
            {
                worker::StreamSlotReadAdmission::Invocation(
                    request
                        .invocation_key
                        .ok_or_else(|| {
                            WorkerExecutorError::invalid_request(
                                "an invocation stream read requires an invocation key",
                            )
                        })?
                        .into(),
                )
            }
            _ => {
                return Err(WorkerExecutorError::invalid_request(
                    "invalid stream read admission",
                ));
            }
        };
        let session = match admission {
            worker::StreamSlotReadAdmission::Invocation(_) => None,
            _ => Some(request.session),
        };
        Ok(Self {
            session,
            route_scope: request.route_scope,
            slot: request.slot,
            from_offset,
            max_items: request.max_items,
            max_bytes: request.max_bytes,
            wait_millis: request.wait_millis,
            expected_method: request.expected_method,
            admission,
            await_outcome: request.await_outcome,
        })
    }
}

impl TryFrom<worker::ReadStreamSlotResult> for proto::ReadStreamSlotSuccess {
    type Error = WorkerExecutorError;

    fn try_from(value: worker::ReadStreamSlotResult) -> Result<Self, Self::Error> {
        use proto::stream_slot_invocation_outcome::Outcome;
        Ok(Self {
            items: value
                .items
                .into_iter()
                .map(|item: worker::StreamSlotItem| proto::StreamSlotItem {
                    offset: item.offset.0.to_vec(),
                    content: Some(match item.content {
                        worker::StreamSlotItemContent::Value(value) => {
                            proto::stream_slot_item::Content::Value(value)
                        }
                        worker::StreamSlotItemContent::PackedU8(bytes) => {
                            proto::stream_slot_item::Content::PackedU8(bytes)
                        }
                    }),
                })
                .collect(),
            next_offset: value
                .next_offset
                .map(|offset| offset.0.to_vec())
                .unwrap_or_default(),
            closed: value.closed,
            cancelled: value.cancelled,
            element_schema: value.element_schema.map(Into::into),
            queued: value.queued,
            content_type: value.content_type.into(),
            up_to_date: value.up_to_date,
            head_offset: value
                .head_offset
                .map(|offset| offset.0.to_vec())
                .unwrap_or_default(),
            stream_identity: value.stream_identity,
            slots: value.slots,
            tombstoned: value.tombstoned,
            writable: value.writable,
            fork: value.fork,
            invocation_key: Some(value.invocation_key.into()),
            expiry_policy: Some(expiry_policy_to_proto(value.expiry_policy)),
            expiry_deadline_millis: value.expiry_deadline_millis,
            agent_fingerprint: Some(value.agent_fingerprint.0.into()),
            stream_id: value.stream_id.map(|stream_id| stream_id.0.into()),
            terminal: value
                .terminal
                .map(TryInto::try_into)
                .transpose()
                .map_err(WorkerExecutorError::runtime)?,
            outcome: value
                .outcome
                .map(|outcome| proto::StreamSlotInvocationOutcome {
                    outcome: Some(match outcome {
                        Ok(()) => Outcome::Completed(Empty {}),
                        Err(error) => Outcome::Failed(error.into()),
                    }),
                }),
            value_parts: value
                .value_parts
                .map(TryInto::try_into)
                .transpose()
                .map_err(WorkerExecutorError::runtime)?,
        })
    }
}

impl From<proto::AppendToStreamSlotRequest> for worker::AppendToStreamSlotRequest {
    fn from(request: proto::AppendToStreamSlotRequest) -> Self {
        Self {
            session: request.session,
            route_scope: request.route_scope,
            slot: request.slot,
            payload: request.payload.map(|payload| match payload {
                proto::append_to_stream_slot_request::Payload::Values(values) => {
                    worker::AppendStreamSlotPayload::Values(values.values)
                }
                proto::append_to_stream_slot_request::Payload::PackedU8(bytes) => {
                    worker::AppendStreamSlotPayload::PackedU8(bytes)
                }
            }),
            close: request.close,
            stream_sequence: request.stream_sequence,
            expected_invocation_key: request
                .expected_invocation_key
                .map(|key| golem_common::model::InvocationId(key.into())),
            expected_agent_fingerprint: request
                .expected_agent_fingerprint
                .map(|fingerprint| golem_common::model::AgentFingerprint(fingerprint.into())),
            producer: request.producer.map(|producer| worker::StreamSlotProducer {
                id: producer.id,
                epoch: producer.epoch,
                sequence: producer.sequence,
            }),
            expected_method: request.expected_method,
        }
    }
}

impl From<worker::AppendToStreamSlotResult> for proto::AppendToStreamSlotResponse {
    fn from(result: worker::AppendToStreamSlotResult) -> Self {
        use proto::append_to_stream_slot_response::Result as Outcome;
        Self {
            result: Some(match result.outcome {
                worker::AppendStreamSlotOutcome::Accepted(offset) => {
                    Outcome::Accepted(proto::AppendAccepted {
                        offset: offset.0.to_vec(),
                    })
                }
                worker::AppendStreamSlotOutcome::Duplicate {
                    offset,
                    highest_sequence,
                } => Outcome::Duplicate(proto::AppendDuplicate {
                    offset: offset.0.to_vec(),
                    highest_sequence,
                }),
                worker::AppendStreamSlotOutcome::EpochFenced(current_epoch) => {
                    Outcome::EpochFenced(proto::AppendEpochFenced { current_epoch })
                }
                worker::AppendStreamSlotOutcome::SequenceGap { expected, received } => {
                    Outcome::SequenceGap(proto::AppendSequenceGap { expected, received })
                }
                worker::AppendStreamSlotOutcome::Closed => Outcome::Closed(Empty {}),
                worker::AppendStreamSlotOutcome::StreamSequenceConflict => {
                    Outcome::StreamSequenceConflict(Empty {})
                }
                worker::AppendStreamSlotOutcome::NotFound => Outcome::NotFound(Empty {}),
                worker::AppendStreamSlotOutcome::Gone => Outcome::Gone(Empty {}),
                worker::AppendStreamSlotOutcome::ReadOnly => Outcome::ReadOnly(Empty {}),
            }),
            invocation_key: result.invocation_key.map(Into::into),
            expiry_policy: result.expiry_policy.map(expiry_policy_to_proto),
            expiry_deadline_millis: result.expiry_deadline_millis,
            stream_head_offset: result
                .stream_head_offset
                .map(|offset| offset.0.to_vec())
                .unwrap_or_default(),
            stream_closed: result.stream_closed,
        }
    }
}

impl TryFrom<proto::ExportStreamControl> for worker::ExportStreamControlRequest {
    type Error = WorkerExecutorError;

    fn try_from(request: proto::ExportStreamControl) -> Result<Self, Self::Error> {
        let slot = match (request.slot, request.invocation_key, request.slot_writable) {
            (None, None, None) => None,
            (Some(name), Some(decided_invocation), Some(decided_writable)) => {
                Some(worker::ExportSlotDelete {
                    name,
                    decided_invocation: InvocationId(decided_invocation.into()),
                    decided_writable,
                })
            }
            (Some(_), _, _) => {
                return Err(WorkerExecutorError::invalid_request(
                    "a slot control must name the decided invocation and slot direction",
                ));
            }
            (None, _, _) => {
                return Err(WorkerExecutorError::invalid_request(
                    "a session control names no decided invocation or slot direction",
                ));
            }
        };
        Ok(Self {
            requester: super::extract_caller(&request.caller)?,
            session: request.session,
            route_scope: request.route_scope,
            slot,
            expected_method: request.expected_method,
        })
    }
}

impl From<worker::ExportStreamControlResult> for proto::ExportStreamControlResult {
    fn from(result: worker::ExportStreamControlResult) -> Self {
        match result {
            worker::ExportStreamControlResult::Applied => Self::Applied,
            worker::ExportStreamControlResult::NotFound => Self::NotFound,
            worker::ExportStreamControlResult::Gone => Self::Gone,
        }
    }
}

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static>
    WorkerExecutorImpl<Ctx, Svcs>
{
    pub(super) async fn stream_slot_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
        auth_ctx: Option<golem::auth::AuthCtx>,
    ) -> Result<
        (
            Arc<Worker<Ctx>>,
            Option<Arc<crate::worker::EphemeralResponseLease>>,
        ),
        DurableStreamRemoteError<WorkerExecutorError>,
    > {
        self.ensure_worker_belongs_to_this_executor(owned_agent_id)?;
        let auth_ctx: AuthCtx = auth_ctx
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth_ctx
            .authorize_system_only("access authorized Durable Streams slot")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
        Worker::<Ctx>::find_durable_stream_worker(self, owned_agent_id)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))
            .map_err(Into::into)
    }

    pub(super) async fn create_stream_session_internal(
        &self,
        request: golem::workerexecutor::v1::CreateStreamSessionRequest,
    ) -> Result<golem::workerexecutor::v1::CreateStreamSessionSuccess, WorkerExecutorError> {
        let public_session_id = request.public_session_id;
        let route_scope = request.route_scope;
        golem_common::model::durable_stream::validate_durable_stream_route_scope(&route_scope)
            .map_err(WorkerExecutorError::invalid_request)?;
        golem_common::model::invocation_session_public::validate_durable_stream_session_id(
            &public_session_id,
        )
        .map_err(WorkerExecutorError::invalid_request)?;
        let expiry_policy = stream_slots::expiry_policy_from_proto(request.expiry_policy)?;
        let mut request = request
            .invocation
            .ok_or_else(|| WorkerExecutorError::invalid_request("invocation not found"))?;
        let auth: AuthCtx = request
            .auth_ctx
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("auth_ctx not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        auth.authorize_system_only("create authorized Durable Streams session")
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
        let resolved = self.resolve_request_target(&request).await?;
        let id = resolved.owned_agent_id.clone();
        self.ensure_worker_belongs_to_this_executor(&id)?;
        // An expected fingerprint names the incarnation that the caller's decision allowed. A
        // missing agent or another incarnation fails as not found before anything is created.
        let expected_fingerprint = request
            .expected_callee_fingerprint
            .map(|fingerprint| golem_common::model::AgentFingerprint(fingerprint.into()));
        let (worker, _response_lease) = match self
            .get_or_create_pending_for_lookup(&request, &resolved, expected_fingerprint)
            .await?
        {
            Some(worker) => worker,
            None => {
                self.get_or_create_pending_with_freshness(
                    &request,
                    &resolved,
                    InvocationFreshnessDisposition::MayExist,
                    None,
                )
                .await?
            }
        };
        let operation = request
            .method_name
            .as_deref()
            .ok_or_else(|| WorkerExecutorError::invalid_request("method_name not found"))?;
        let admission = worker
            .begin_stream_session_creation(public_session_id, route_scope, operation, expiry_policy)
            .await?;
        let key = *admission.invocation_key();
        request.idempotency_key =
            Some(golem_common::model::IdempotencyKey::from_uuid(key.0).into());
        let method_name = request
            .method_name
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("method_name not found"))?;
        let attempt_id = golem_common::model::durable_stream::AttemptId(
            request
                .attempt_id
                .ok_or_else(|| WorkerExecutorError::invalid_request("attempt_id not found"))?
                .into(),
        );
        request.expected_callee_fingerprint =
            Some(worker.get_initial_worker_metadata().fingerprint.0.into());
        let invocation = AgentInvocation::AgentMethod {
            idempotency_key: key,
            method_name,
            allow_streams: true,
            input: super::invocation_session::capture_method_input(&request)?,
            ancestors: Default::default(),
            invocation_context: from_proto_invocation_context(&request.context)
                .limit_depth(worker.config().limits.max_invocation_context_stack_depth),
            caller: request.caller()?,
            scope_card: request
                .scope_card
                .clone()
                .map(TryInto::try_into)
                .transpose()
                .map_err(WorkerExecutorError::permission_denied)?,
            authority: None,
        };
        let acceptance = super::capture_session_acceptance(
            &request,
            worker
                .config()
                .limits
                .live_stream_event_broadcast_capacity
                .get(),
        )?;
        let result = worker
            .create_stream_session(invocation, acceptance, attempt_id, admission)
            .await?;
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::oplog::OplogIndex;
    use test_r::test;

    #[test]
    fn stream_slot_read_result_preserves_page_and_item_boundaries() {
        let first = StreamOffset::new(OplogIndex::from_u64(23), 1);
        let second = StreamOffset::new(OplogIndex::from_u64(27), 3);
        let head = StreamOffset::new(OplogIndex::from_u64(31), 0);
        let schema = golem_common::schema::SchemaGraph::empty();
        let expected_schema = schema.clone().into();
        let fork = proto::ForkStreamSlotSuccess {
            replayed: true,
            source_path: "/streams/source/input".into(),
            fork_offset: first.0.to_vec(),
            sub_offset: 2,
            oplog_index: 23,
            invocation_key: Some(uuid::Uuid::from_u128(906).into()),
        };
        let result = proto::ReadStreamSlotSuccess::try_from(worker::ReadStreamSlotResult {
            items: vec![
                worker::StreamSlotItem {
                    offset: first,
                    content: worker::StreamSlotItemContent::Value(vec![7, 2]),
                },
                worker::StreamSlotItem {
                    offset: second,
                    content: worker::StreamSlotItemContent::PackedU8(vec![0, 255, 13]),
                },
            ],
            next_offset: Some(second),
            head_offset: Some(head),
            closed: true,
            cancelled: false,
            queued: false,
            element_schema: Some(schema),
            content_type: "application/octet-stream",
            up_to_date: false,
            stream_identity: "identity".into(),
            slots: vec!["a".into(), "b".into()],
            tombstoned: false,
            writable: true,
            fork: Some(fork.clone()),
            invocation_key: uuid::Uuid::from_u128(905).into(),
            expiry_policy: StreamSessionExpiryPolicy::Sliding { ttl_seconds: 30 },
            expiry_deadline_millis: Some(40_000),
            agent_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from_u128(907)),
            stream_id: Some(golem_common::model::durable_stream::StreamId(
                uuid::Uuid::from_u128(908),
            )),
            terminal: Some(golem_common::model::durable_stream::StreamTerminal::Finished),
            outcome: Some(Err(WorkerExecutorError::InvocationCancelled)),
            value_parts: None,
        })
        .unwrap();
        assert_eq!(
            result.agent_fingerprint,
            Some(uuid::Uuid::from_u128(907).into())
        );
        assert_eq!(result.stream_id, Some(uuid::Uuid::from_u128(908).into()));
        assert!(matches!(
            result.terminal.and_then(|terminal| terminal.terminal),
            Some(golem_api_grpc::proto::golem::worker::stream_terminal::Terminal::Finished(_))
        ));
        assert!(matches!(
            result.outcome.and_then(|outcome| outcome.outcome),
            Some(proto::stream_slot_invocation_outcome::Outcome::Failed(_))
        ));
        assert_eq!(
            result.items,
            vec![
                proto::StreamSlotItem {
                    offset: first.0.to_vec(),
                    content: Some(proto::stream_slot_item::Content::Value(vec![7, 2]))
                },
                proto::StreamSlotItem {
                    offset: second.0.to_vec(),
                    content: Some(proto::stream_slot_item::Content::PackedU8(vec![0, 255, 13]))
                },
            ]
        );
        assert_eq!(result.next_offset, second.0.to_vec());
        assert_eq!(result.head_offset, head.0.to_vec());
        assert!(result.closed);
        assert!(!result.cancelled);
        assert!(!result.up_to_date);
        assert!(!result.tombstoned);
        assert!(result.writable);
        assert_eq!(result.element_schema, Some(expected_schema));
        assert_eq!(result.content_type, "application/octet-stream");
        assert_eq!(result.stream_identity, "identity");
        assert_eq!(result.slots, vec!["a", "b"]);
        assert_eq!(result.fork, Some(fork));
    }

    #[test]
    fn stream_slot_read_conversion_preserves_offsets_and_limits() {
        let offset = StreamOffset::new(OplogIndex::from_u64(257), 3);
        let request = proto::ReadStreamSlotRequest {
            session: "session-1".into(),
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            slot: "input".into(),
            expected_method: "run".into(),
            from_offset: offset.0.to_vec(),
            max_items: 7,
            max_bytes: 203,
            wait_millis: 19,
            admission: proto::StreamSlotReadAdmission::Head as i32,
            ..Default::default()
        };
        let domain = worker::ReadStreamSlotRequest::try_from(request.clone()).unwrap();
        assert_eq!(domain.from_offset, Some(offset));
        assert_eq!(domain.session.as_deref(), Some("session-1"));
        assert_eq!(domain.route_scope, request.route_scope);
        assert_eq!(domain.slot, "input");
        assert_eq!(domain.expected_method, "run");
        assert_eq!(
            (domain.max_items, domain.max_bytes, domain.wait_millis),
            (7, 203, 19)
        );
        for invalid in [vec![0; 23], vec![0; 25], vec![255; 24]] {
            assert!(
                worker::ReadStreamSlotRequest::try_from(proto::ReadStreamSlotRequest {
                    from_offset: invalid,
                    ..request.clone()
                })
                .is_err()
            );
        }
        assert_eq!(
            worker::ReadStreamSlotRequest::try_from(proto::ReadStreamSlotRequest {
                from_offset: vec![],
                ..request.clone()
            })
            .unwrap()
            .from_offset,
            None
        );

        // A touching read names the invocation it was decided on; a HEAD names none.
        let key = golem_common::model::InvocationId(uuid::Uuid::from_u128(0x1a));
        let touching = proto::ReadStreamSlotRequest {
            admission: proto::StreamSlotReadAdmission::TouchingOriginGet as i32,
            ..request.clone()
        };
        assert!(worker::ReadStreamSlotRequest::try_from(touching.clone()).is_err());
        assert!(matches!(
            worker::ReadStreamSlotRequest::try_from(proto::ReadStreamSlotRequest {
                invocation_key: Some(key.0.into()),
                ..touching
            })
            .unwrap()
            .admission,
            worker::StreamSlotReadAdmission::TouchingOriginGet(decided) if decided == key
        ));
        assert!(
            worker::ReadStreamSlotRequest::try_from(proto::ReadStreamSlotRequest {
                invocation_key: Some(key.0.into()),
                ..request.clone()
            })
            .is_err()
        );

        for invocation_key in [None, Some(key)] {
            assert!(matches!(
                worker::ReadStreamSlotRequest::try_from(proto::ReadStreamSlotRequest {
                    admission: proto::StreamSlotReadAdmission::WaitReady as i32,
                    invocation_key: invocation_key.map(|key| key.0.into()),
                    ..request.clone()
                })
                .unwrap()
                .admission,
                worker::StreamSlotReadAdmission::WaitReady(pin) if pin == invocation_key
            ));
        }

        // An invocation read names its invocation and carries no session and no route scope.
        let invocation_read = proto::ReadStreamSlotRequest {
            admission: proto::StreamSlotReadAdmission::Invocation as i32,
            session: String::new(),
            route_scope: String::new(),
            invocation_key: Some(key.0.into()),
            ..request
        };
        let domain = worker::ReadStreamSlotRequest::try_from(invocation_read.clone()).unwrap();
        assert!(matches!(
            domain.admission,
            worker::StreamSlotReadAdmission::Invocation(read) if read == key
        ));
        assert_eq!(domain.session, None);
        for invalid in [
            proto::ReadStreamSlotRequest {
                invocation_key: None,
                ..invocation_read.clone()
            },
            proto::ReadStreamSlotRequest {
                session: "session-1".into(),
                ..invocation_read.clone()
            },
            proto::ReadStreamSlotRequest {
                route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                ..invocation_read
            },
        ] {
            assert!(
                worker::ReadStreamSlotRequest::try_from(invalid).is_err(),
                "an invocation read without a key, or with a session or route scope, is invalid"
            );
        }
    }

    #[test]
    fn stream_slot_append_conversion_preserves_absent_and_empty_payloads() {
        use proto::append_to_stream_slot_request::Payload;
        let request = proto::AppendToStreamSlotRequest {
            session: "session-2".into(),
            route_scope: "[\"environment\",\"1\",\"route\"]".into(),
            slot: "bytes".into(),
            expected_method: "write".into(),
            close: true,
            ..Default::default()
        };
        let plain = worker::AppendToStreamSlotRequest::from(request.clone());
        assert!(plain.payload.is_none());
        assert!(plain.producer.is_none());
        assert!(plain.close);
        assert_eq!(plain.session, "session-2");
        assert_eq!(plain.route_scope, request.route_scope);
        assert_eq!(plain.slot, "bytes");
        assert_eq!(plain.expected_method, "write");
        let empty = worker::AppendToStreamSlotRequest::from(proto::AppendToStreamSlotRequest {
            payload: Some(Payload::PackedU8(vec![])),
            ..request.clone()
        });
        assert!(
            matches!(empty.payload, Some(worker::AppendStreamSlotPayload::PackedU8(bytes)) if bytes.is_empty())
        );
        let values = worker::AppendToStreamSlotRequest::from(proto::AppendToStreamSlotRequest {
            payload: Some(Payload::Values(proto::TypedStreamSlotItems {
                values: vec![vec![1, 2], vec![3]],
            })),
            producer: Some(proto::ExternalStreamProducer {
                id: "client-3".into(),
                epoch: 11,
                sequence: 29,
            }),
            ..request
        });
        assert!(
            matches!(values.payload, Some(worker::AppendStreamSlotPayload::Values(values)) if values == vec![vec![1, 2], vec![3]])
        );
        let producer = values.producer.unwrap();
        assert_eq!(producer.id, "client-3");
        assert_eq!(producer.epoch, 11);
        assert_eq!(producer.sequence, 29);
    }

    #[test]
    fn stream_slot_append_outcomes_keep_sequence_coordinates_distinct() {
        use proto::append_to_stream_slot_response::Result as Outcome;
        let result = |outcome| worker::AppendToStreamSlotResult {
            outcome,
            invocation_key: None,
            expiry_policy: None,
            expiry_deadline_millis: None,
            stream_head_offset: None,
            stream_closed: None,
        };
        let offset = StreamOffset::new(OplogIndex::from_u64(531), 2);
        let mut duplicate_result = result(worker::AppendStreamSlotOutcome::Duplicate {
            offset,
            highest_sequence: Some(17),
        });
        duplicate_result.stream_head_offset = Some(offset);
        duplicate_result.stream_closed = Some(true);
        let duplicate = proto::AppendToStreamSlotResponse::from(duplicate_result);
        assert_eq!(
            duplicate.result,
            Some(Outcome::Duplicate(proto::AppendDuplicate {
                offset: offset.0.to_vec(),
                highest_sequence: Some(17)
            }))
        );
        assert_eq!(duplicate.stream_head_offset, offset.0.to_vec());
        assert_eq!(duplicate.stream_closed, Some(true));
        let gap = proto::AppendToStreamSlotResponse::from(result(
            worker::AppendStreamSlotOutcome::SequenceGap {
                expected: 7,
                received: 11,
            },
        ));
        assert_eq!(
            gap.result,
            Some(Outcome::SequenceGap(proto::AppendSequenceGap {
                expected: 7,
                received: 11
            }))
        );
        for (domain, expected) in [
            (
                worker::AppendStreamSlotOutcome::Closed,
                Outcome::Closed(Empty {}),
            ),
            (
                worker::AppendStreamSlotOutcome::NotFound,
                Outcome::NotFound(Empty {}),
            ),
            (
                worker::AppendStreamSlotOutcome::Gone,
                Outcome::Gone(Empty {}),
            ),
            (
                worker::AppendStreamSlotOutcome::ReadOnly,
                Outcome::ReadOnly(Empty {}),
            ),
        ] {
            assert_eq!(
                proto::AppendToStreamSlotResponse::from(result(domain)).result,
                Some(expected)
            );
        }
    }
}
