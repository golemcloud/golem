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

use test_r::test;

#[test]
fn invocation_handle_terminals_roundtrip_without_losing_tool_schemas() {
    use super::types::{
        SerializableCustomToolError, SerializableInvocationOutput, SerializableRpcError,
        SerializableToolError, SerializableToolInvocationResult,
    };
    use crate::schema::{
        FromSchema, IntoTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    };

    for result in [
        Ok(SerializableInvocationOutput::Agent(SchemaValue::String(
            "agent-value".into(),
        ))),
        Ok(SerializableInvocationOutput::Agent(SchemaValue::Tuple {
            elements: vec![],
        })),
        Ok(SerializableInvocationOutput::Tool(
            SerializableToolInvocationResult { result: None },
        )),
        Ok(SerializableInvocationOutput::Tool(
            SerializableToolInvocationResult {
                result: Some(Box::new(
                    ("tool-value".to_string(), 71_u32)
                        .into_typed_schema_value()
                        .unwrap(),
                )),
            },
        )),
        Err(SerializableRpcError::RemoteToolError {
            error: Box::new(SerializableToolError::CustomError(Box::new(
                SerializableCustomToolError {
                    name: "missing-record".into(),
                    payload: (29_u64, "reason".to_string())
                        .into_typed_schema_value()
                        .unwrap(),
                },
            ))),
        }),
        Err(SerializableRpcError::ResourceExhausted {
            details: "attachment limit".into(),
        }),
        Err(SerializableRpcError::RemoteToolError {
            error: Box::new(SerializableToolError::CustomError(Box::new(
                SerializableCustomToolError {
                    name: "secret-error".into(),
                    payload: TypedSchemaValue::new(
                        SchemaGraph::anonymous(SchemaType::secret(Default::default())),
                        SchemaValue::Secret(crate::schema::schema_value::SecretValuePayload {
                            secret_id: uuid::Uuid::from_u128(71),
                            environment_id: uuid::Uuid::from_u128(29).into(),
                            owner: crate::schema::schema_value::SecretOwner::Environment,
                            config_key: Some(vec!["credential".into()]),
                            resolved_at: jiff::Timestamp::UNIX_EPOCH,
                            category: None,
                        }),
                    ),
                },
            ))),
        }),
    ] {
        let response = super::HostResponseGolemRpcInvocationAwait { result };
        let bytes =
            desert_rust::serialize_to_byte_vec(&super::HostResponse::from(response.clone()))
                .unwrap();
        let decoded: super::HostResponse = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(
            super::HostResponseGolemRpcInvocationAwait::try_from(decoded).unwrap(),
            response
        );
        let typed = response.clone().into_typed_schema_value().unwrap();
        assert_eq!(
            super::HostResponseGolemRpcInvocationAwait::from_value(typed.value()).unwrap(),
            response
        );
    }
}

fn substitution_fixture() -> Vec<super::types::SecretSubstitution> {
    use super::types::{SecretSubstitution, SecretSubstitutionAuth, SecretSubstitutionLocation};
    use crate::schema::schema_value::SecretOwner;
    use uuid::Uuid;

    vec![
        SecretSubstitution {
            environment_id: Uuid::from_u128(11).into(),
            owner: SecretOwner::Environment,
            secret_id: Uuid::from_u128(31),
            path: vec!["stripe".into()],
            revision: 3_u64.try_into().unwrap(),
            location: SecretSubstitutionLocation::Header("authorization".into()),
            auth: Some(SecretSubstitutionAuth::OAuthClientCredentials),
            deployment_revision: Some(12_u64.try_into().unwrap()),
        },
        SecretSubstitution {
            environment_id: Uuid::from_u128(19).into(),
            owner: SecretOwner::Tool {
                tool_name: "checkout".into(),
            },
            secret_id: Uuid::from_u128(71),
            path: vec!["github".into(), "u1".into()],
            revision: 7_u64.try_into().unwrap(),
            location: SecretSubstitutionLocation::Query,
            auth: None,
            deployment_revision: None,
        },
    ]
}

fn assert_public_substitutions(request: super::HostRequest) {
    use crate::schema::SchemaValue;

    let http = matches!(&request, super::HostRequest::P3HttpClientSend(_));
    let public = super::public_egress::host_request_to_public_value(request).unwrap();
    let field = |value: &SchemaValue, index: usize| match value {
        SchemaValue::Record { fields } => fields.get(index).cloned().unwrap(),
        _ => panic!("expected a request record, got {value:?}"),
    };
    let substitutions = if http {
        field(&field(public.value(), 0), 6)
    } else {
        field(public.value(), 3)
    };
    assert_eq!(
        substitutions,
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("‹secret stripe r3›".into()),
                SchemaValue::String("‹secret github.u1 r7›".into()),
            ],
        }
    );
}

mod tool_attachment {
    use crate::base_model::OplogIndex;
    use crate::base_model::durable_stream::StreamConsumerObservation;
    use crate::base_model::oplog::attachment::*;
    use crate::base_model::regions::{DeletedRegions, OplogRegion};
    use crate::model::oplog::payload::tool_attachment::*;
    use test_r::test;

    fn index(value: u64) -> OplogIndex {
        OplogIndex::from_u64(value)
    }
    fn fixture() -> (ToolAttachmentHistory, ToolAttachmentReadObservation) {
        let attachment = ToolAttachmentId {
            creation_start: index(2),
            slot: ToolAttachmentSlot::Stdout,
        };
        let request = ToolAttachmentWriteRequest::new(attachment, 0, b"abcdefghijklm");
        let outcome = ToolAttachmentWriteOutcome::Accepted;
        let mut history = ToolAttachmentHistory::default();
        history.writes.insert(
            index(7),
            outcome.metadata(&request, index(4), true).unwrap(),
        );
        let read = ToolAttachmentReadObservation {
            attachment,
            logical_invocation: uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543210).into(),
            observation: StreamConsumerObservation::Guest {
                parent_start_index: Some(index(3)),
                invocation: None,
            },
            ordinal: 3,
            read_attempt_ordinal: 7,
            outcome: ToolAttachmentReadOutcome::RawBytes {
                end: AcceptedAttachmentWriteEnd(index(7)),
                offset: 3,
                length: 8,
            },
            reobserves: None,
        };
        (history, read)
    }

    #[test]
    fn attachment_deleted_observation_missing_source_is_not_removal() {
        let (mut history, read) = fixture();
        history.observations.insert(index(10), read);
        history.writes.clear();
        let deleted = DeletedRegions::from_regions([OplogRegion::from_range(10..=15)]);
        history.retain_history(&deleted);
        assert_eq!(
            history.validate_observations(&deleted),
            Err(ToolAttachmentHistoryError::MissingAcceptance)
        );
    }

    #[test]
    fn attachment_consumer_payload_ownership_and_lengths() {
        let (mut history, mut read) = fixture();
        assert_eq!(
            history.validate_read_payload(index(10), &read, Some(b"12345678")),
            Ok(())
        );
        assert_eq!(
            history.validate_read_payload(index(10), &read, None),
            Err(ToolAttachmentHistoryError::InvalidEffect)
        );
        assert_eq!(
            history.validate_read_payload(index(10), &read, Some(b"1234567")),
            Err(ToolAttachmentHistoryError::InvalidRange)
        );
        read.outcome = ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(index(7)));
        assert_eq!(
            history.validate_read_payload(index(10), &read, Some(b"abcdefghijklm")),
            Ok(())
        );
        assert_eq!(
            history.validate_read_payload(index(10), &read, Some(b"12345678")),
            Err(ToolAttachmentHistoryError::InvalidRange)
        );
        history.controls.insert(
            index(9),
            ToolAttachmentControlMetadata {
                attachment: read.attachment,
                producer_start: None,
                entity_parent_start: None,
                transition: ToolAttachmentControl::TerminalSelected(
                    ToolAttachmentTerminal::Application(ByteStreamCloseCause::Failed(
                        ByteStreamFailure::Abandoned,
                    )),
                ),
                retained: true,
            },
        );
        for outcome in [
            ToolAttachmentReadOutcome::Eof {
                terminal_index: index(9),
            },
            ToolAttachmentReadOutcome::Error {
                terminal_index: index(9),
                failure: ByteStreamFailure::Abandoned,
            },
        ] {
            read.outcome = outcome;
            assert_eq!(
                history.validate_read_payload(index(10), &read, None),
                Ok(())
            );
            assert_eq!(
                history.validate_read_payload(index(10), &read, Some(b"")),
                Err(ToolAttachmentHistoryError::InvalidEffect)
            );
        }
        let (original_history, original) = fixture();
        history = original_history;
        history.observations.insert(index(10), original.clone());
        read = original.clone();
        read.reobserves = Some(index(10));
        history.observations.insert(index(20), read.clone());
        read.reobserves = Some(index(20));
        assert_eq!(
            history.validate_read_payload(index(30), &read, None),
            Ok(())
        );
        assert_eq!(
            history.validate_read_payload(index(30), &read, Some(b"12345678")),
            Err(ToolAttachmentHistoryError::InvalidEffect)
        );
        history.observations.insert(index(30), read);
        let deleted = DeletedRegions::from_regions([OplogRegion::from_range(10..=20)]);
        assert_eq!(history.validate_observations(&deleted), Ok(()));
        history.observations.insert(index(40), original);
        assert_eq!(
            history.validate_observations(&deleted),
            Err(ToolAttachmentHistoryError::DuplicateObservation)
        );
    }

    #[test]
    fn attachment_reference_validates_asymmetric_ranges() {
        let (history, mut read) = fixture();
        assert_eq!(history.validate_read(index(10), &read), Ok(()));
        for (offset, length) in [(11, 3), (u64::MAX, 2), (3, 0), (14, 1)] {
            read.outcome = ToolAttachmentReadOutcome::RawBytes {
                end: AcceptedAttachmentWriteEnd(index(7)),
                offset,
                length,
            };
            assert_eq!(
                history.validate_read(index(10), &read),
                Err(ToolAttachmentHistoryError::InvalidRange)
            );
        }
        read.outcome = ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(index(7)));
        assert_eq!(history.validate_read(index(10), &read), Ok(()));
        assert_eq!(
            history.validate_read(index(7), &read),
            Err(ToolAttachmentHistoryError::InvalidChronology)
        );
        read.attachment.slot = ToolAttachmentSlot::Stderr;
        assert_eq!(
            history.validate_read(index(10), &read),
            Err(ToolAttachmentHistoryError::WrongAttachment)
        );
    }

    #[test]
    fn attachment_reference_requires_retained_nonempty_acceptance() {
        let (mut history, read) = fixture();
        let request = ToolAttachmentWriteRequest::new(read.attachment, 0, b"abcdefghijklm");
        let rejection = ToolAttachmentWriteOutcome::Rejected(StreamWriteError::Closed(
            ByteStreamCloseCause::ConsumerCancelled,
        ));
        history.writes.insert(
            index(7),
            rejection.metadata(&request, index(4), true).unwrap(),
        );
        assert_eq!(
            history.validate_read(index(10), &read),
            Err(ToolAttachmentHistoryError::NotAccepted)
        );
        history.writes.get_mut(&index(7)).unwrap().accepted_length = Some(0);
        assert_eq!(
            history.validate_read(index(10), &read),
            Err(ToolAttachmentHistoryError::NotAccepted)
        );
        history.writes.get_mut(&index(7)).unwrap().accepted_length = Some(13);
        history.writes.get_mut(&index(7)).unwrap().retained = false;
        assert_eq!(
            history.validate_read(index(10), &read),
            Err(ToolAttachmentHistoryError::RemovedAcceptance)
        );
        history.writes.clear();
        assert_eq!(
            history.validate_read(index(10), &read),
            Err(ToolAttachmentHistoryError::MissingAcceptance)
        );
    }

    #[test]
    fn attachment_rollback_preserves_acceptance_and_logical_reobservation() {
        let (mut history, read) = fixture();
        // The old observation is removed from the retained branch but available
        // as metadata for validating its replacement.
        history.observations.insert(index(10), read.clone());
        let mut replacement = read.clone();
        replacement.reobserves = Some(index(10));
        replacement.read_attempt_ordinal = 2;
        replacement.observation = StreamConsumerObservation::Guest {
            parent_start_index: Some(index(16)),
            invocation: None,
        };
        assert_eq!(history.validate_read(index(20), &replacement), Ok(()));
        history.observations.insert(index(20), replacement.clone());
        assert_eq!(
            history.validate_observations(&DeletedRegions::new()),
            Err(ToolAttachmentHistoryError::DuplicateObservation)
        );
        let deleted = DeletedRegions::from_regions([OplogRegion::from_range(10..=15)]);
        history.retain_history(&deleted);
        assert_eq!(history.validate_observations(&deleted), Ok(()));
        let mut host_read = read.clone();
        host_read.observation = StreamConsumerObservation::Host;
        history.observations.insert(index(10), host_read);
        assert_eq!(history.validate_read(index(20), &replacement), Ok(()));
        assert_eq!(history.validate_observations(&deleted), Ok(()));
        assert_eq!(
            history.validate_observations(&DeletedRegions::new()),
            Err(ToolAttachmentHistoryError::DuplicateObservation)
        );
        let mut host_replacement = replacement.clone();
        host_replacement.observation = StreamConsumerObservation::Host;
        assert_eq!(history.validate_read(index(20), &host_replacement), Ok(()));
        history.observations.insert(index(10), read.clone());
        assert_eq!(history.validate_read(index(20), &host_replacement), Ok(()));
        let mut invalid_original = read.clone();
        invalid_original.observation = StreamConsumerObservation::Guest {
            parent_start_index: Some(index(11)),
            invocation: None,
        };
        history.observations.insert(index(10), invalid_original);
        assert_eq!(
            history.validate_observations(&deleted),
            Err(ToolAttachmentHistoryError::InvalidChronology)
        );
        history.observations.insert(index(10), read.clone());
        assert_eq!(history.writes[&index(7)].accepted_length, Some(13));
        assert!(history.writes[&index(7)].retained);
        let mut different_range = replacement.clone();
        different_range.outcome = ToolAttachmentReadOutcome::RawBytes {
            end: AcceptedAttachmentWriteEnd(index(7)),
            offset: 4,
            length: 7,
        };
        assert_eq!(
            history.validate_read(index(20), &different_range),
            Err(ToolAttachmentHistoryError::DifferentObservation)
        );
        replacement.ordinal += 1;
        assert_eq!(
            history.validate_read(index(20), &replacement),
            Err(ToolAttachmentHistoryError::DifferentObservation)
        );
        replacement = read.clone();
        // With no retained observation, the accepted bytes can be read again.
        history.observations.clear();
        assert_eq!(history.validate_read(index(20), &replacement), Ok(()));
        replacement.reobserves = Some(index(10));
        assert_eq!(
            history.validate_read(index(20), &replacement),
            Err(ToolAttachmentHistoryError::MissingObservation)
        );
        history.observations.insert(index(10), read);
        history.retain_history(&DeletedRegions::from_regions([OplogRegion::from_range(
            7..=15,
        )]));
        assert_eq!(
            history.validate_read(index(20), &replacement),
            Err(ToolAttachmentHistoryError::RemovedAcceptance)
        );
    }

    #[test]
    fn attachment_rollback_replaces_input_only_when_acceptance_is_removed() {
        let (mut history, read) = fixture();
        history.observations.insert(index(10), read.clone());
        let request = ToolAttachmentWriteRequest::new(read.attachment, 1, b"second");
        history.writes.insert(
            index(19),
            ToolAttachmentWriteOutcome::Accepted
                .metadata(&request, index(18), true)
                .unwrap(),
        );
        let mut replacement = read;
        replacement.outcome =
            ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(index(19)));
        history.observations.insert(index(20), replacement);
        let read_only_cut = DeletedRegions::from_regions([OplogRegion::from_range(10..=15)]);
        history.retain_history(&read_only_cut);
        assert_eq!(
            history.validate_observations(&read_only_cut),
            Err(ToolAttachmentHistoryError::DuplicateObservation)
        );
        let source_cut = DeletedRegions::from_regions([OplogRegion::from_range(4..=15)]);
        history.retain_history(&source_cut);
        assert_eq!(history.validate_observations(&source_cut), Ok(()));
        let inconsistent_cut = DeletedRegions::from_regions([OplogRegion::from_range(4..=7)]);
        history.retain_history(&inconsistent_cut);
        assert_eq!(
            history.validate_observations(&inconsistent_cut),
            Err(ToolAttachmentHistoryError::RemovedAcceptance)
        );
    }

    #[test]
    fn attachment_owner_control_retention_tracks_parent_without_changing_logical_reads() {
        let (mut history, mut read) = fixture();
        history.writes.clear();
        history.controls.insert(
            index(9),
            ToolAttachmentControlMetadata {
                attachment: read.attachment,
                producer_start: None,
                entity_parent_start: Some(index(1)),
                transition: ToolAttachmentControl::TerminalSelected(
                    ToolAttachmentTerminal::HostResourceExhausted,
                ),
                retained: true,
            },
        );
        read.outcome = ToolAttachmentReadOutcome::Error {
            terminal_index: index(9),
            failure: ByteStreamFailure::ResourceExhausted,
        };
        history.observations.insert(index(10), read.clone());
        let mut replacement = read.clone();
        replacement.reobserves = Some(index(10));
        history.observations.insert(index(20), replacement);
        let read_cut = DeletedRegions::from_regions([OplogRegion::from_range(10..=15)]);
        history.retain_history(&read_cut);
        assert_eq!(history.validate_observations(&read_cut), Ok(()));
        assert_eq!(history.controls[&index(9)].producer_start, None);

        let parent_cut = DeletedRegions::from_regions([
            OplogRegion::from_range(1..=1),
            OplogRegion::from_range(10..=15),
        ]);
        history.retain_history(&parent_cut);
        assert!(!history.controls[&index(9)].retained);
        assert!(history.source_was_removed(&read));
        assert_eq!(
            history.validate_observations(&parent_cut),
            Err(ToolAttachmentHistoryError::RemovedAcceptance)
        );
        let mut projection = ToolAttachmentProjection::default();
        projection
            .advance_to(index(9), &history, &parent_cut)
            .unwrap();
        assert!(projection.attachment(&read.attachment).is_none());
        assert_eq!(history.observations[&index(10)], read);
    }

    #[test]
    fn attachment_terminal_reobservation_requires_the_same_retained_source() {
        for error in [false, true] {
            let (mut history, mut read) = fixture();
            history.controls.insert(
                index(9),
                ToolAttachmentControlMetadata {
                    attachment: read.attachment,
                    producer_start: Some(index(8)),
                    entity_parent_start: None,
                    transition: ToolAttachmentControl::TerminalSelected(
                        ToolAttachmentTerminal::Application(ByteStreamCloseCause::Failed(
                            ByteStreamFailure::Abandoned,
                        )),
                    ),
                    retained: true,
                },
            );
            read.outcome = if error {
                ToolAttachmentReadOutcome::Error {
                    terminal_index: index(9),
                    failure: ByteStreamFailure::Abandoned,
                }
            } else {
                ToolAttachmentReadOutcome::Eof {
                    terminal_index: index(9),
                }
            };
            history.observations.insert(index(10), read.clone());
            let mut replacement = read;
            replacement.reobserves = Some(index(10));
            history.observations.insert(index(20), replacement.clone());
            let read_cut = DeletedRegions::from_regions([OplogRegion::from_range(10..=15)]);
            history.retain_history(&read_cut);
            assert_eq!(history.validate_observations(&read_cut), Ok(()));
            history.controls.insert(
                index(18),
                ToolAttachmentControlMetadata {
                    producer_start: Some(index(17)),
                    ..history.controls[&index(9)].clone()
                },
            );
            match &mut replacement.outcome {
                ToolAttachmentReadOutcome::Error { terminal_index, .. }
                | ToolAttachmentReadOutcome::Eof { terminal_index } => *terminal_index = index(18),
                _ => unreachable!(),
            }
            assert_eq!(
                history.validate_read(index(20), &replacement),
                Err(ToolAttachmentHistoryError::DifferentObservation)
            );
            let source_cut = DeletedRegions::from_regions([OplogRegion::from_range(8..=15)]);
            history.retain_history(&source_cut);
            assert_eq!(
                history.validate_observations(&source_cut),
                Err(ToolAttachmentHistoryError::RemovedAcceptance)
            );
            replacement.reobserves = None;
            history.observations.insert(index(20), replacement);
            assert_eq!(history.validate_observations(&source_cut), Ok(()));
        }
    }

    #[test]
    fn attachment_fold_restores_unacknowledged_unread_bytes_only_at_crossed_boundaries() {
        let (mut history, mut read) = fixture();
        let id = read.attachment;
        read.outcome = ToolAttachmentReadOutcome::RawBytes {
            end: AcceptedAttachmentWriteEnd(index(7)),
            offset: 0,
            length: 5,
        };
        history.observations.insert(index(10), read.clone());
        let cancelled = ToolAttachmentTerminal::Application(ByteStreamCloseCause::Failed(
            ByteStreamFailure::Cancelled,
        ));
        history.controls.insert(
            index(12),
            ToolAttachmentControlMetadata {
                attachment: id,
                producer_start: None,
                entity_parent_start: None,
                transition: ToolAttachmentControl::TerminalSelected(cancelled.clone()),
                retained: true,
            },
        );
        let retained = DeletedRegions::new();
        let mut projection = ToolAttachmentProjection::default();
        projection
            .advance_to(index(6), &history, &retained)
            .unwrap();
        assert!(projection.attachment(&id).is_none());
        projection
            .advance_to(index(7), &history, &retained)
            .unwrap();
        assert_eq!(
            projection.attachment(&id).unwrap().unread[&index(7)],
            ToolAttachmentUnreadRange {
                offset: 0,
                length: 13
            }
        );
        projection
            .advance_to(index(12), &history, &retained)
            .unwrap();
        let state = projection.attachment(&id).unwrap();
        assert_eq!(
            state.unread[&index(7)],
            ToolAttachmentUnreadRange {
                offset: 5,
                length: 8
            }
        );
        assert_eq!(state.terminal, Some(cancelled));

        let deleted = DeletedRegions::from_regions([OplogRegion::from_range(10..=11)]);
        history.retain_history(&deleted);
        let mut reconstructed = ToolAttachmentProjection::default();
        reconstructed
            .advance_to(index(12), &history, &deleted)
            .unwrap();
        assert_eq!(
            reconstructed.attachment(&id).unwrap().unread[&index(7)],
            ToolAttachmentUnreadRange {
                offset: 0,
                length: 13
            }
        );
        read.reobserves = Some(index(10));
        history.observations.insert(index(15), read);
        history.validate_observations(&deleted).unwrap();
        reconstructed
            .advance_to(index(15), &history, &deleted)
            .unwrap();
        assert_eq!(
            reconstructed.attachment(&id).unwrap().unread[&index(7)],
            ToolAttachmentUnreadRange {
                offset: 5,
                length: 8
            }
        );
        history.controls.insert(
            index(16),
            ToolAttachmentControlMetadata {
                attachment: id,
                producer_start: None,
                entity_parent_start: None,
                transition: ToolAttachmentControl::ReaderDiscarded,
                retained: true,
            },
        );
        reconstructed
            .advance_to(index(16), &history, &deleted)
            .unwrap();
        let state = reconstructed.attachment(&id).unwrap();
        assert!(state.unread.is_empty());
        assert!(state.reader_discarded);
        assert_eq!(state.terminal, projection.attachment(&id).unwrap().terminal);

        let removed_write = DeletedRegions::from_regions([OplogRegion::from_range(7..=11)]);
        history.retain_history(&removed_write);
        let mut invalid = ToolAttachmentProjection::default();
        assert_eq!(
            invalid.advance_to(index(15), &history, &removed_write),
            Err(ToolAttachmentHistoryError::RemovedAcceptance)
        );
    }

    #[test]
    fn attachment_fold_keeps_error_delivery_separate_from_eof() {
        let (mut history, mut read) = fixture();
        let id = read.attachment;
        read.outcome = ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(index(7)));
        history.observations.insert(index(10), read.clone());
        history.controls.insert(
            index(11),
            ToolAttachmentControlMetadata {
                attachment: id,
                producer_start: Some(index(9)),
                entity_parent_start: None,
                retained: true,
                transition: ToolAttachmentControl::TerminalSelected(
                    ToolAttachmentTerminal::HostResourceExhausted,
                ),
            },
        );
        read.ordinal += 1;
        read.outcome = ToolAttachmentReadOutcome::Eof {
            terminal_index: index(11),
        };
        history.observations.insert(index(12), read.clone());
        let retained = DeletedRegions::new();
        assert_eq!(
            ToolAttachmentProjection::default().advance_to(index(12), &history, &retained),
            Err(ToolAttachmentHistoryError::InvalidEffect)
        );
        read.outcome = ToolAttachmentReadOutcome::Error {
            terminal_index: index(11),
            failure: ByteStreamFailure::ResourceExhausted,
        };
        history.observations.insert(index(12), read.clone());
        read.ordinal += 1;
        read.outcome = ToolAttachmentReadOutcome::Eof {
            terminal_index: index(11),
        };
        history.observations.insert(index(13), read);
        let mut projection = ToolAttachmentProjection::default();
        projection
            .advance_to(index(13), &history, &retained)
            .unwrap();
        let state = projection.attachment(&id).unwrap();
        assert!(state.error_observed);
        assert!(state.unread.is_empty());
        assert_eq!(
            state.terminal,
            Some(ToolAttachmentTerminal::HostResourceExhausted)
        );
        // Successful no-op producer Ends add no control effect. A second
        // selection is invalid even when it repeats the same cause.
        history.controls.insert(
            index(14),
            ToolAttachmentControlMetadata {
                attachment: id,
                producer_start: Some(index(9)),
                entity_parent_start: None,
                retained: true,
                transition: ToolAttachmentControl::TerminalSelected(
                    ToolAttachmentTerminal::HostResourceExhausted,
                ),
            },
        );
        assert_eq!(
            projection.advance_to(index(14), &history, &retained),
            Err(ToolAttachmentHistoryError::InvalidEffect)
        );
        let deleted = DeletedRegions::from_regions([OplogRegion::from_range(9..=9)]);
        history.retain_history(&deleted);
        let mut rolled_back = ToolAttachmentProjection::default();
        rolled_back
            .advance_to(index(11), &history, &deleted)
            .unwrap();
        assert!(rolled_back.attachment(&id).unwrap().terminal.is_none());
        history.observations.clear();
        history.controls.clear();
        history
            .writes
            .get_mut(&index(7))
            .unwrap()
            .attachment
            .creation_start = OplogIndex::NONE;
        assert_eq!(
            ToolAttachmentProjection::default().advance_to(index(7), &history, &retained),
            Err(ToolAttachmentHistoryError::InvalidChronology)
        );
    }

    #[test]
    fn attachment_payloads_validate_input_and_roundtrip() {
        let (_, read) = fixture();
        let request = ToolAttachmentWriteRequest::new(read.attachment, 7, b"asymmetric-body");
        assert!(request.matches_input(b"asymmetric-body"));
        assert!(!request.matches_input(b"asymmetric-bodx"));
        let outcomes = [
            ToolAttachmentWriteOutcome::Accepted,
            ToolAttachmentWriteOutcome::Discarded,
            ToolAttachmentWriteOutcome::Rejected(StreamWriteError::ConcurrentOperation),
            ToolAttachmentWriteOutcome::HostResourceExhausted,
        ];
        for outcome in outcomes {
            assert!(outcome.validate(&request));
            let encoded = desert_rust::serialize_to_byte_vec(&outcome).unwrap();
            let decoded: ToolAttachmentWriteOutcome = desert_rust::deserialize(&encoded).unwrap();
            assert_eq!(outcome, decoded);
        }
        let host_exhausted = ToolAttachmentWriteOutcome::HostResourceExhausted;
        assert_eq!(
            host_exhausted.result(),
            Err(StreamWriteError::Closed(ByteStreamCloseCause::Failed(
                ByteStreamFailure::ResourceExhausted
            )))
        );
        assert_eq!(
            host_exhausted
                .metadata(&request, index(4), true)
                .unwrap()
                .accepted_length,
            None
        );
        assert!(!ToolAttachmentWriteOutcome::Empty.validate(&request));
        assert!(
            ToolAttachmentWriteOutcome::Empty.validate(&ToolAttachmentWriteRequest::new(
                read.attachment,
                8,
                &[]
            ))
        );
        let empty = ToolAttachmentWriteRequest::new(read.attachment, 8, &[]);
        assert!(!ToolAttachmentWriteOutcome::Accepted.validate(&empty));
        assert!(!ToolAttachmentWriteOutcome::HostResourceExhausted.validate(&empty));
        assert!(!ToolAttachmentWriteOutcome::Discarded.validate(&empty));
        assert!(
            ToolAttachmentWriteOutcome::Rejected(StreamWriteError::ConcurrentOperation)
                .validate(&empty)
        );
        assert!(
            !ToolAttachmentWriteOutcome::Rejected(StreamWriteError::Closed(
                ByteStreamCloseCause::Finished,
            ))
            .validate(&empty)
        );
        let record = ToolAttachmentRecord::Read(read);
        let encoded = desert_rust::serialize_to_byte_vec(&record).unwrap();
        let decoded: ToolAttachmentRecord = desert_rust::deserialize(&encoded).unwrap();
        assert_eq!(record, decoded);
    }

    #[test]
    fn attachment_host_payload_declarations_roundtrip() {
        use crate::model::oplog::payload::*;
        let (_, mut read) = fixture();
        for outcome in [
            ToolAttachmentTerminalOutcome::Selected(ToolAttachmentTerminal::Application(
                ByteStreamCloseCause::Failed(ByteStreamFailure::Failed(
                    "stream producer failed".into(),
                )),
            )),
            ToolAttachmentTerminalOutcome::Selected(ToolAttachmentTerminal::HostResourceExhausted),
            ToolAttachmentTerminalOutcome::Unchanged,
            ToolAttachmentTerminalOutcome::Rejected(StreamWriteError::Closed(
                ByteStreamCloseCause::Finished,
            )),
        ] {
            let bytes = desert_rust::serialize_to_byte_vec(&outcome).unwrap();
            let decoded: ToolAttachmentTerminalOutcome = desert_rust::deserialize(&bytes).unwrap();
            assert_eq!(decoded, outcome);
            assert_eq!(decoded.result(), outcome.result());
            super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolStdinFinish>(
                HostRequestToolAttachmentFinish {
                    attachment: read.attachment,
                    operation_ordinal: 9,
                },
                HostResponseToolAttachmentTerminalResult { outcome },
            );
        }
        for failure in [
            ByteStreamFailure::Cancelled,
            ByteStreamFailure::Abandoned,
            ByteStreamFailure::ResourceExhausted,
            ByteStreamFailure::Failed("exact message".into()),
        ] {
            read.outcome = ToolAttachmentReadOutcome::Error {
                terminal_index: index(9),
                failure: failure.clone(),
            };
            let record = ToolAttachmentRecord::Read(read.clone());
            let bytes = desert_rust::serialize_to_byte_vec(&record).unwrap();
            assert_eq!(
                desert_rust::deserialize::<ToolAttachmentRecord>(&bytes).unwrap(),
                record
            );
            let response: HostResponse = HostResponseToolAttachmentClosed {
                cause: ByteStreamCloseCause::Failed(failure),
            }
            .into();
            let bytes = desert_rust::serialize_to_byte_vec(&response).unwrap();
            assert_eq!(
                desert_rust::deserialize::<HostResponse>(&bytes).unwrap(),
                response
            );
        }
        let response: HostResponse = HostResponseToolAttachmentCreated {
            created: ToolAttachmentCreated {
                attachment: read.attachment,
                capacity_bytes: 7919,
            },
        }
        .into();
        let bytes = desert_rust::serialize_to_byte_vec(&response).unwrap();
        assert_eq!(
            desert_rust::deserialize::<HostResponse>(&bytes).unwrap(),
            response
        );
        let request: HostRequest = HostRequestToolAttachmentWrite {
            request: ToolAttachmentWriteRequest::new(read.attachment, 3, b"abc"),
        }
        .into();
        let bytes = desert_rust::serialize_to_byte_vec(&request).unwrap();
        assert_eq!(
            desert_rust::deserialize::<HostRequest>(&bytes).unwrap(),
            request
        );
        let name = host_functions::HostFunctionName::GolemToolOutputWrite;
        let bytes = desert_rust::serialize_to_byte_vec(&name).unwrap();
        assert_eq!(
            desert_rust::deserialize::<host_functions::HostFunctionName>(&bytes).unwrap(),
            name
        );
        super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolOutputWrite>(
            HostRequestToolAttachmentWrite {
                request: ToolAttachmentWriteRequest::new(read.attachment, 4, b"schema-body"),
            },
            HostResponseToolAttachmentWrite {
                outcome: ToolAttachmentWriteOutcome::Accepted,
            },
        );
        super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolCreateStdin>(
            HostRequestNoInput {},
            HostResponseToolAttachmentCreated {
                created: ToolAttachmentCreated {
                    attachment: read.attachment,
                    capacity_bytes: 7919,
                },
            },
        );
        super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolStdinFinish>(
            HostRequestToolAttachmentFinish {
                attachment: read.attachment,
                operation_ordinal: 5,
            },
            HostResponseToolAttachmentTerminalResult {
                outcome: ToolAttachmentTerminalOutcome::Selected(
                    ToolAttachmentTerminal::Application(ByteStreamCloseCause::Finished),
                ),
            },
        );
        super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolOutputFail>(
            HostRequestToolAttachmentFail {
                attachment: read.attachment,
                operation_ordinal: 6,
                reason: ByteStreamFailure::Abandoned,
            },
            HostResponseToolAttachmentTerminalResult {
                outcome: ToolAttachmentTerminalOutcome::Rejected(StreamWriteError::Closed(
                    ByteStreamCloseCause::Finished,
                )),
            },
        );
        super::assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolStdinWait>(
            HostRequestToolAttachmentEndpoint {
                attachment: read.attachment,
                operation_ordinal: 1,
            },
            HostResponseToolAttachmentClosed {
                cause: ByteStreamCloseCause::ConsumerCancelled,
            },
        );
    }
}

use super::{
    HostRequestGolemApiGetAgents, HostRequestGolemApiRevertAgent,
    HostRequestGolemContextSpanAttributes, HostRequestGolemContextSpanResource,
    HostRequestGolemRpcInvoke, HostResponseGolemApiAgents,
};
use crate::model::agent::{
    AgentTypeName, ResolvedRevert, RevertLastInvocations, RevertToOplogIndex, RevertWorkerTarget,
};
use crate::model::card::{CardId, ScopeCard};
use crate::model::component::{ComponentId, ComponentRevision};
use crate::model::deployment::DeploymentRevision;
use crate::model::durable_stream::StreamInvocationId;
use crate::model::entity::{EntityCallMode, ToolInputDecodeFailure};
use crate::model::environment::EnvironmentId;
use crate::model::invocation_context::{AttributeValue, SpanId};
use crate::model::oplog::host_functions::{
    GolemPermissionsDerivePersist, GolemPermissionsInstallChildPersist,
    GolemPermissionsInstallTransfer, HostFunctionName,
};
use crate::model::oplog::payload::types::{
    SerializableDiscoveredTools, SerializableMcpImportDiscovery, SerializableToolDiscoverySnapshot,
};
use crate::model::oplog::raw_types::SpanData;
use crate::model::oplog::types::{
    SerializableCustomToolError, SerializableDateTime, SerializableEntityBodyExecution,
    SerializableFileKind, SerializableFileStat, SerializableHttpErrorCode, SerializableHttpMethod,
    SerializableIpAddress, SerializableIpAddresses, SerializableP3FileSystemError,
    SerializableP3FsErrorCode, SerializableP3HttpBodyChunk, SerializableP3HttpClientSend,
    SerializableP3HttpClientSendResult, SerializableP3HttpConsumeBodyResult,
    SerializableP3HttpRequestBodyFrame, SerializableP3HttpRequestOptions, SerializableP3HttpScheme,
    SerializableP3IpSocketAddress, SerializableP3SocketErrorCode, SerializableP3TcpChunk,
    SerializableP3UdpDatagram, SerializableP3UdpEndpoint, SerializableResponseHeaders,
    SerializableRpcError, SerializableToolAdmissionRefusal, SerializableToolError,
    SerializableToolInvocationResult, SerializableToolOperationTerminal,
    SerializableToolResultValue, SerializableToolRpcError, SerializableToolStructuredResult,
};
use crate::model::oplog::{
    HostPayloadPair, HostRequest, HostRequestCliEnvironmentGetEnvironment,
    HostRequestEntityInvocation, HostRequestFileSystemPath, HostRequestFileSystemPermissionCheck,
    HostRequestGolemAgentGetAgentTypeByAgentId, HostRequestGolemApiOplogEnrich,
    HostRequestGolemApiOplogRead, HostRequestGolemToolGetTool,
    HostRequestGolemToolInvocationRejected, HostRequestGolemToolInvoke,
    HostRequestGolemToolResponseSecretHoldAdmission, HostRequestKVCacheKey,
    HostRequestKVCacheKeyAndTtl, HostRequestKVCacheKeyValueAndTtl,
    HostRequestMonotonicClockDuration, HostRequestMonotonicClockTimestamp, HostRequestNoInput,
    HostRequestP3HttpClientRequestBodyFrame, HostRequestP3HttpClientSend,
    HostRequestP3SocketsConnect, HostRequestP3SocketsUdpSend, HostRequestRandomBytes,
    HostRequestSocketsTcpConnectPermissionCheck, HostResponse,
    HostResponseCliEnvironmentGetEnvironment, HostResponseEntityInvocation,
    HostResponseGolemAgentAgentType, HostResponseGolemApiOplogChunk,
    HostResponseGolemApiOplogEntries, HostResponseGolemApiUnit,
    HostResponseGolemRpcInvocationAccepted, HostResponseGolemToolInvokeResult,
    HostResponseGolemToolResponseSecretHoldAdmission, HostResponseGolemToolTool,
    HostResponseGolemToolTools, HostResponseKVDelete, HostResponseKVGet, HostResponseKVUnit,
    HostResponseMonotonicClockTimestamp, HostResponseP3BlobstoreIncomingValueStream,
    HostResponseP3FileSystemStat, HostResponseP3FileSystemWriteAdmission,
    HostResponseP3HttpClientConsumeBodyChunk, HostResponseP3HttpClientConsumeBodyResult,
    HostResponseP3HttpClientRequestBodyTransmission, HostResponseP3HttpClientSendResult,
    HostResponseP3KeyvalueIncomingValueStream, HostResponseP3MonotonicClockUnit,
    HostResponseP3SocketsTcpAcquire, HostResponseP3SocketsTcpReceive,
    HostResponseP3SocketsTcpReceiveChunk, HostResponseP3SocketsTcpSend,
    HostResponseP3SocketsTcpSendChunk, HostResponseP3SocketsUdpReceive,
    HostResponseP3SocketsUdpSend, HostResponsePermissionCheck, HostResponseRandomBytes,
    HostResponseRandomSeed, HostResponseRandomU64, HostResponseWallClock, host_functions,
};
use crate::model::{AgentFingerprint, AgentId, IdempotencyKey, InvocationId, OplogIndex};
use crate::model::{ScanCursor, Timestamp};
use crate::schema::tool::{CommandNode, CommandTree, DiscoveredTool, Doc, Globals, Tool};
use crate::schema::{
    FromSchema, IntoTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
};
use iso8601_timestamp as iso_ts;
use proptest::collection::vec;
use proptest::option::of;
use proptest::prelude::*;
use proptest::strategy::LazyJust;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::ops::Add;
use std::time::{Duration, SystemTime};
use wasmtime_wasi::StreamError;
use wasmtime_wasi::p2::bindings::sockets::network::IpAddress;
use wasmtime_wasi_http::p2::bindings::http::types::{
    DnsErrorPayload, ErrorCode, FieldSizePayload, TlsAlertReceivedPayload,
};

#[test]
fn installed_child_persistence_has_a_distinct_host_function_name() {
    let function_name = HostFunctionName::GolemPermissionsInstallChildPersist;
    assert_eq!(
        GolemPermissionsInstallChildPersist::FQFN,
        "golem::permissions::wallet::persist-installed-child-card"
    );
    assert_ne!(
        GolemPermissionsInstallChildPersist::FQFN,
        GolemPermissionsDerivePersist::FQFN
    );
    assert_eq!(
        HostFunctionName::from(GolemPermissionsInstallChildPersist::FQFN),
        function_name
    );
    let bytes = desert_rust::serialize_to_byte_vec(&function_name).unwrap();
    let decoded: HostFunctionName = desert_rust::deserialize(&bytes).unwrap();
    assert_eq!(decoded, function_name);
}

#[test]
fn http_request_write_acknowledgements_roundtrip() {
    use super::types::SerializableP3HttpWriteOutcome;
    use super::{HostRequestP3HttpRequestBodyWrite, HostResponseP3HttpRequestBodyWrite};

    for outcome in [
        SerializableP3HttpWriteOutcome::Completed(11),
        SerializableP3HttpWriteOutcome::Cancelled(3),
        SerializableP3HttpWriteOutcome::Dropped(0),
    ] {
        let request = HostRequestP3HttpRequestBodyWrite {
            sequence: 7,
            offered: 19,
            outcome,
        };
        let response = HostResponseP3HttpRequestBodyWrite {};
        assert_host_payload_pair_roundtrip::<host_functions::P3HttpRequestContentsWrite>(
            request.clone(),
            response.clone(),
        );
        assert_host_payload_pair_schema_roundtrip::<host_functions::P3HttpRequestContentsWrite>(
            request.clone(),
            response.clone(),
        );
        assert_host_payload_pair_roundtrip::<host_functions::P3HttpRequestTrailersWrite>(
            request.clone(),
            response.clone(),
        );
        assert_host_payload_pair_schema_roundtrip::<host_functions::P3HttpRequestTrailersWrite>(
            request.clone(),
            response,
        );
    }
}

#[test]
fn websocket_reconstruction_policy_and_session_loss_roundtrip() {
    use super::types::{SerializableWebsocketError, SerializableWebsocketReconstructionPolicy};
    use super::{HostRequestWebsocketConnect, HostResponseWebsocketConnectResponse};

    for reconstruction_policy in [
        SerializableWebsocketReconstructionPolicy::ReconnectAutomatically,
        SerializableWebsocketReconstructionPolicy::ReportConnectionLoss,
    ] {
        let request = HostRequestWebsocketConnect {
            url: "wss://example.com/session?generation=7".to_string(),
            headers: Some(vec![(
                "X-Session".to_string(),
                "asymmetric-session".to_string(),
            )]),
            reconstruction_policy,
            substitutions: substitution_fixture(),
        };
        assert_public_substitutions(request.clone().into());
        for result in [Ok(()), Err(SerializableWebsocketError::SessionLost)] {
            let response = HostResponseWebsocketConnectResponse { result };
            assert_host_payload_pair_roundtrip::<host_functions::WebsocketClientConnect>(
                request.clone(),
                response.clone(),
            );
            assert_host_payload_pair_schema_roundtrip::<host_functions::WebsocketClientConnect>(
                request.clone(),
                response,
            );
        }
    }
}

#[test]
fn card_transfer_has_a_distinct_host_function_name() {
    let function_name = HostFunctionName::GolemPermissionsInstallTransfer;
    assert_eq!(
        GolemPermissionsInstallTransfer::FQFN,
        "golem::permissions::wallet::install-card-transfer"
    );
    assert_ne!(
        GolemPermissionsInstallTransfer::FQFN,
        GolemPermissionsInstallChildPersist::FQFN
    );
    assert_eq!(
        HostFunctionName::from(GolemPermissionsInstallTransfer::FQFN),
        function_name
    );
    let bytes = desert_rust::serialize_to_byte_vec(&function_name).unwrap();
    let decoded: HostFunctionName = desert_rust::deserialize(&bytes).unwrap();
    assert_eq!(decoded, function_name);
}

#[test]
fn rpc_durable_request_captures_scope_card_streaming_origin_and_ancestry_deterministically() {
    let scope_card = ScopeCard {
        scope_card_id: CardId(uuid::Uuid::from_u128(1)),
        root_card_ids: vec![CardId(uuid::Uuid::from_u128(2))],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let request = HostRequestGolemRpcInvoke {
        remote_agent_id: AgentId::from_parts(7, 1),
        request_key: crate::model::InvocationRequestKey::Internal(IdempotencyKey::new(
            "scope-card-call".to_string(),
        )),
        method_name: "run".to_string(),
        input: SchemaValue::Tuple {
            elements: Vec::new(),
        },
        logical_streaming_origin: Some(StreamInvocationId {
            callee_environment_id: EnvironmentId::new(),
            callee: AgentId::from_parts(7, 2),
            callee_fingerprint: AgentFingerprint(uuid::Uuid::from_u128(3)),
            idempotency_key: uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543211).into(),
        }),
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: Some(scope_card),
        ancestors: [
            (
                AgentId::from_parts(7, 3),
                crate::base_model::AncestorInvocation::Invocation(crate::model::InvocationId(
                    uuid::Uuid::from_u128(4),
                )),
            ),
            (
                AgentId::from_parts(7, 3),
                crate::base_model::AncestorInvocation::AgentWork,
            ),
        ]
        .into_iter()
        .collect(),
    };

    let first = desert_rust::serialize_to_byte_vec(&request).unwrap();
    let second = desert_rust::serialize_to_byte_vec(&request).unwrap();
    let decoded: HostRequestGolemRpcInvoke = desert_rust::deserialize(&first).unwrap();

    assert_eq!(first, second);
    assert_eq!(decoded, request);
}

#[test]
fn accepted_invocation_round_trips_its_final_id_and_its_refusal() {
    let invocation_id = crate::model::OwnedInvocationId::internal(
        AgentId::from_parts(7, 1),
        AgentFingerprint(uuid::Uuid::from_u128(42)),
        "run",
        &IdempotencyKey::from("child"),
    );
    let denied = SerializableRpcError::Denied {
        details: "agent:invoke is not permitted".to_string(),
    };
    for accepted in [
        HostResponseGolemRpcInvocationAccepted {
            result: Ok(invocation_id),
        },
        HostResponseGolemRpcInvocationAccepted {
            result: Err(denied),
        },
    ] {
        let response: HostResponse = accepted.clone().into();
        let encoded = crate::serialization::serialize(&response).unwrap();
        let decoded: HostResponse = crate::serialization::deserialize(&encoded).unwrap();
        assert_eq!(
            HostResponseGolemRpcInvocationAccepted::try_from(decoded).unwrap(),
            accepted
        );
    }
}

fn datetime_strat()
-> impl Strategy<Value = wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime> {
    (0..(u64::MAX / 1_000_000_000), 0..1_000_000_000u32).prop_map(|(seconds, nanoseconds)| {
        wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
            seconds,
            nanoseconds,
        }
    })
}

fn systemtime_strat() -> impl Strategy<Value = SystemTime> {
    // Covers pre-epoch instants too: `seconds` is the floored second offset from
    // the epoch, `nanoseconds` the non-negative offset within that second.
    (
        -(i64::MAX / 1_000_000_000)..(i64::MAX / 1_000_000_000),
        0..1_000_000_000u32,
    )
        .prop_map(|(seconds, nanoseconds)| {
            if seconds >= 0 {
                SystemTime::UNIX_EPOCH.add(Duration::new(seconds as u64, nanoseconds))
            } else {
                SystemTime::UNIX_EPOCH - Duration::new(seconds.unsigned_abs(), 0)
                    + Duration::new(0, nanoseconds)
            }
        })
}

fn ipaddress_strat() -> impl Strategy<Value = IpAddress> {
    prop_oneof! {
        (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()).prop_map(|(a, b, c, d)| IpAddress::Ipv4((a, b, c, d))),
        (any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>()).prop_map(|(a, b, c, d, e, f, g, h)| IpAddress::Ipv6((a, b, c, d, e, f, g, h))),
    }
}

fn span_data_strat() -> impl Strategy<Value = SpanData> {
    prop_oneof![
        (
            any::<u64>().prop_map(|x| SpanId(NonZeroU64::new(x + 1).unwrap())),
            any::<i64>(),
            of(any::<u64>().prop_map(|x| SpanId(NonZeroU64::new(x + 1).unwrap()))),
            vec((any::<String>(), any::<String>()), 0..5).prop_map(|v| {
                v.into_iter()
                    .map(|(k, v)| (k, AttributeValue::String(v)))
                    .collect()
            }),
            any::<bool>()
        )
            .prop_map(|(span_id, _start, parent_id, attributes, inherited)| {
                SpanData::LocalSpan {
                    span_id,
                    start: Timestamp(iso_ts::Timestamp::parse("2023-01-01T00:00:00Z").unwrap()),
                    parent_id,
                    linked_context: None,
                    attributes,
                    inherited,
                }
            }),
        any::<u64>()
            .prop_map(|x| SpanId(NonZeroU64::new(x + 1).unwrap()))
            .prop_map(|span_id| SpanData::ExternalSpan { span_id }),
    ]
}

proptest! {
    #[test]
    fn roundtrip_wall_clock_datetime(value in datetime_strat()) {
        let serialized: SerializableDateTime = value.into();
        let result: wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime = serialized.into();
        prop_assert_eq!(value.seconds, result.seconds);
        prop_assert_eq!(value.nanoseconds, result.nanoseconds);
    }

    #[test]
    fn roundtrip_systemtime(value in systemtime_strat()) {
        let serialized: SerializableDateTime = value.into();
        let result: SystemTime = serialized.into();
        prop_assert_eq!(value, result);
    }

    #[test]
    fn roundtrip_ipaddress(value in ipaddress_strat()) {
        let serialized: SerializableIpAddress = value.into();
        let result: IpAddress = serialized.into();

        match (value, result) {
            (IpAddress::Ipv4(value), IpAddress::Ipv4(result)) => {
                prop_assert_eq!(value, result);
            },
            (IpAddress::Ipv6(value), IpAddress::Ipv6(result)) => {
                prop_assert_eq!(value, result);
            },
            _ => prop_assert!(false),
        }
    }

    #[test]
    fn roundtrip_ipaddresses(value in vec(ipaddress_strat(), 0..100)) {
        let serialized: SerializableIpAddresses = value.clone().into();
        let result: Vec<IpAddress> = serialized.into();

        for (value, result) in value.into_iter().zip(result.into_iter()) {
            match (value, result) {
                (IpAddress::Ipv4(value), IpAddress::Ipv4(result)) => {
                    prop_assert_eq!(value, result);
                },
                (IpAddress::Ipv6(value), IpAddress::Ipv6(result)) => {
                    prop_assert_eq!(value, result);
                },
                _ => prop_assert!(false),
            }
        }
    }
}

#[test]
fn pre_epoch_systemtime_to_serializable_datetime() {
    // 2.75 seconds before the epoch: floored seconds is -3 with 250ms on top
    let value = SystemTime::UNIX_EPOCH - Duration::new(2, 750_000_000);
    let serialized: SerializableDateTime = value.into();
    assert_eq!(serialized.seconds, -3);
    assert_eq!(serialized.nanoseconds, 250_000_000);

    let result: SystemTime = serialized.into();
    assert_eq!(value, result);
}

#[test]
fn pre_epoch_whole_second_systemtime_to_serializable_datetime() {
    let value = SystemTime::UNIX_EPOCH - Duration::new(5, 0);
    let serialized: SerializableDateTime = value.into();
    assert_eq!(serialized.seconds, -5);
    assert_eq!(serialized.nanoseconds, 0);

    let result: SystemTime = serialized.into();
    assert_eq!(value, result);
}

#[test]
fn one_nanosecond_before_epoch_roundtrips() {
    let value = SystemTime::UNIX_EPOCH - Duration::new(0, 1);
    let serialized: SerializableDateTime = value.into();
    assert_eq!(serialized.seconds, -1);
    assert_eq!(serialized.nanoseconds, 999_999_999);

    let result: SystemTime = serialized.into();
    assert_eq!(value, result);
}

#[test]
fn one_second_before_epoch_roundtrips() {
    let value = SystemTime::UNIX_EPOCH - Duration::new(1, 0);
    let serialized: SerializableDateTime = value.into();
    assert_eq!(serialized.seconds, -1);
    assert_eq!(serialized.nanoseconds, 0);

    let result: SystemTime = serialized.into();
    assert_eq!(value, result);
}

#[test]
fn earliest_i64_second_systemtime_roundtrips_if_representable() {
    // epoch - 2^63 seconds is exactly SerializableDateTime { i64::MIN, 0 }
    if let Some(value) = SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(1u64 << 63)) {
        let serialized: SerializableDateTime = value.into();
        assert_eq!(serialized.seconds, i64::MIN);
        assert_eq!(serialized.nanoseconds, 0);

        let result: SystemTime = serialized.into();
        assert_eq!(value, result);
    }
}

#[test]
fn fractional_instant_with_floored_i64_min_seconds_roundtrips_if_representable() {
    // epoch - (2^63 - 0.25) seconds: floored seconds is i64::MIN with 250ms on top
    if let Some(value) =
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new((1u64 << 63) - 1, 750_000_000))
    {
        let serialized: SerializableDateTime = value.into();
        assert_eq!(serialized.seconds, i64::MIN);
        assert_eq!(serialized.nanoseconds, 250_000_000);

        let result: SystemTime = serialized.into();
        assert_eq!(value, result);
    }
}

#[test]
fn pre_epoch_systemtime_beyond_i64_seconds_saturates_if_representable() {
    // epoch - (2^63 seconds + 1ns) is below SerializableDateTime's range
    if let Some(value) = SystemTime::UNIX_EPOCH.checked_sub(Duration::new(1u64 << 63, 1)) {
        let serialized: SerializableDateTime = value.into();
        assert_eq!(serialized.seconds, i64::MIN);
        assert_eq!(serialized.nanoseconds, 0);
    }
}

#[test]
fn post_epoch_systemtime_beyond_i64_seconds_saturates_if_representable() {
    if let Some(value) =
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(i64::MAX as u64 + 1))
    {
        let serialized: SerializableDateTime = value.into();
        assert_eq!(serialized.seconds, i64::MAX);
        assert_eq!(serialized.nanoseconds, 999_999_999);
    }
}

#[test]
fn extreme_serializable_datetime_to_datetime_utc_clamps_to_jiff_bounds() {
    let min = SerializableDateTime {
        seconds: i64::MIN,
        nanoseconds: 0,
    };
    let result: jiff::Timestamp = min.into();
    assert_eq!(result, jiff::Timestamp::MIN);

    let max = SerializableDateTime {
        seconds: i64::MAX,
        nanoseconds: 999_999_999,
    };
    let result: jiff::Timestamp = max.into();
    assert_eq!(result, jiff::Timestamp::MAX);
}

#[test]
fn pre_epoch_serializable_datetime_to_p2_datetime_clamps_to_epoch() {
    let value = SerializableDateTime {
        seconds: -3,
        nanoseconds: 250_000_000,
    };
    let result: wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime = value.into();
    assert_eq!(result.seconds, 0);
    assert_eq!(result.nanoseconds, 0);
}

#[test]
fn pre_epoch_serializable_datetime_to_p3_instant_is_lossless() {
    let value = SerializableDateTime {
        seconds: -3,
        nanoseconds: 250_000_000,
    };
    let instant: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant = value.clone().into();
    assert_eq!(instant.seconds, -3);
    assert_eq!(instant.nanoseconds, 250_000_000);

    let result: SerializableDateTime = instant.into();
    assert_eq!(result, value);
}

#[test]
fn pre_epoch_serializable_datetime_to_datetime_utc_roundtrip() {
    let value = SerializableDateTime {
        seconds: -3,
        nanoseconds: 250_000_000,
    };
    let datetime: jiff::Timestamp = value.clone().into();
    assert_eq!(datetime.to_string(), "1969-12-31T23:59:57.25Z");

    let result: SerializableDateTime = datetime.into();
    assert_eq!(result, value);
}

#[test]
fn jiff_oplog_timestamps_use_non_negative_fractional_nanoseconds() {
    for (seconds, nanoseconds) in [(-3, 0), (-3, 1), (-1, 999_999_999), (0, 0), (1, 1)] {
        let value = SerializableDateTime {
            seconds,
            nanoseconds,
        };
        let timestamp: jiff::Timestamp = value.clone().into();
        assert_eq!(
            timestamp.as_nanosecond(),
            i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
        );
        assert_eq!(SerializableDateTime::from(timestamp), value);
    }
}

#[test]
fn entity_invocation_host_payload_pair_roundtrips() {
    fn empty_value() -> TypedSchemaValue {
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
            SchemaValue::Tuple {
                elements: Vec::new(),
            },
        )
    }

    assert_host_payload_pair_roundtrip::<host_functions::GolemEntityInvoke>(
        HostRequestEntityInvocation {
            metadata: vec![1, 2, 3],
            input: empty_value(),
            stream_session_idempotency_key: InvocationId(uuid::Uuid::from_u128(
                0x0123456789abcdef_fedcba9876543210,
            )),
        },
        HostResponseEntityInvocation {
            result: Ok(empty_value()),
        },
    );
}

#[test]
fn agent_type_by_agent_id_host_payload_pair_roundtrips() {
    assert_host_payload_pair_roundtrip::<host_functions::GolemAgentGetAgentTypeByAgentId>(
        HostRequestGolemAgentGetAgentTypeByAgentId {
            agent_id: crate::model::AgentId::from_parts(7, 1),
        },
        HostResponseGolemAgentAgentType {
            result: Ok(None),
            type_id: None,
        },
    );
}

#[test]
fn rpc_resolution_host_payload_pair_roundtrips() {
    use super::{
        HostRequestGolemAgentGetAgentType, HostResponseGolemRpcResolvedAgentType,
        RpcAgentTypeReference,
    };
    use crate::model::account::{AccountEmail, AccountId};
    use crate::model::agent::RegisteredAgentTypeImplementer;
    use crate::model::component::{ComponentId, ComponentRevision};

    let reference = RpcAgentTypeReference {
        agent_type_name: AgentTypeName("Counter".into()),
        type_id: 13u32.try_into().unwrap(),
        implemented_by: RegisteredAgentTypeImplementer {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::try_from(23u64).unwrap(),
            component_name: "selected-provider".into(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("recorded@example.com"),
        },
    };
    for result in [Ok(Some(reference)), Ok(None), Err("lookup failed".into())] {
        assert_host_payload_pair_roundtrip::<host_functions::GolemRpcResolveAgentType>(
            HostRequestGolemAgentGetAgentType {
                agent_type_name: AgentTypeName("Counter".into()),
            },
            HostResponseGolemRpcResolvedAgentType { result },
        );
    }
}

#[test]
fn p3_clock_host_payload_pairs_roundtrip() {
    assert_host_payload_pair_roundtrip::<host_functions::P3SystemClockNow>(
        HostRequestNoInput {},
        HostResponseWallClock {
            time: SerializableDateTime {
                seconds: 123,
                nanoseconds: 456,
            },
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SystemClockGetResolution>(
        HostRequestNoInput {},
        HostResponseMonotonicClockTimestamp { nanos: 1 },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3MonotonicClockNow>(
        HostRequestNoInput {},
        HostResponseMonotonicClockTimestamp { nanos: 2 },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3MonotonicClockGetResolution>(
        HostRequestNoInput {},
        HostResponseMonotonicClockTimestamp { nanos: 3 },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3MonotonicClockWaitUntil>(
        HostRequestMonotonicClockTimestamp { nanos: 4 },
        HostResponseP3MonotonicClockUnit {},
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3MonotonicClockWaitFor>(
        HostRequestMonotonicClockDuration {
            duration_in_nanos: 5,
        },
        HostResponseP3MonotonicClockUnit {},
    );
}

#[test]
fn p3_random_host_payload_pairs_roundtrip() {
    assert_host_payload_pair_roundtrip::<host_functions::P3RandomRandomGetRandomBytes>(
        HostRequestRandomBytes { length: 4 },
        HostResponseRandomBytes {
            bytes: vec![1, 2, 3, 4],
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3RandomRandomGetRandomU64>(
        HostRequestNoInput {},
        HostResponseRandomU64 { value: 42 },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3RandomInsecureGetInsecureRandomBytes>(
        HostRequestRandomBytes { length: 3 },
        HostResponseRandomBytes {
            bytes: vec![5, 6, 7],
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3RandomInsecureGetInsecureRandomU64>(
        HostRequestNoInput {},
        HostResponseRandomU64 { value: 43 },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3RandomInsecureSeedGetInsecureSeed>(
        HostRequestNoInput {},
        HostResponseRandomSeed { lo: 44, hi: 45 },
    );
}

#[test]
fn p3_tcp_socket_host_payload_pairs_roundtrip() {
    let local = SerializableP3IpSocketAddress {
        address: SerializableIpAddress::IPv4 {
            address: [127, 0, 0, 1],
        },
        port: 32123,
        flow_info: None,
        scope_id: None,
    };
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketBind>(
        super::HostRequestP3SocketsBind {
            local_address: local.clone(),
        },
        super::HostResponseP3SocketsBind {
            result: Ok(local.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketConnect>(
        HostRequestP3SocketsConnect {
            remote_address: SerializableP3IpSocketAddress {
                address: SerializableIpAddress::IPv4 {
                    address: [127, 0, 0, 1],
                },
                port: 443,
                flow_info: None,
                scope_id: None,
            },
        },
        super::HostResponseP3SocketsTcpConnect {
            result: Ok((
                local.clone(),
                SerializableP3IpSocketAddress {
                    port: 443,
                    ..local.clone()
                },
            )),
            closed: false,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketConnect>(
        HostRequestP3SocketsConnect {
            remote_address: local,
        },
        super::HostResponseP3SocketsTcpConnect {
            result: Err(SerializableP3SocketErrorCode::ConnectionRefused),
            closed: true,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketSend>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpSend { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketReceive>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpReceive {
            result: Err(SerializableP3SocketErrorCode::ConnectionReset),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketReceiveChunk>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpReceiveChunk {
            chunk: SerializableP3TcpChunk::Data(b"incoming tcp bytes".to_vec()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketReceiveChunk>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpReceiveChunk {
            chunk: SerializableP3TcpChunk::End,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketSendChunk>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpSendChunk { result: Ok(4096) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketSendChunk>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpSendChunk {
            result: Err(SerializableP3SocketErrorCode::ConnectionBroken),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketSendAcquire>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpAcquire { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesTcpSocketReceiveAcquire>(
        HostRequestNoInput {},
        HostResponseP3SocketsTcpAcquire {
            result: Err(SerializableP3SocketErrorCode::InvalidState),
        },
    );
}

#[test]
fn p3_udp_socket_host_payload_pairs_roundtrip() {
    let remote_address = SerializableP3IpSocketAddress {
        address: SerializableIpAddress::IPv4 {
            address: [127, 0, 0, 1],
        },
        port: 1234,
        flow_info: None,
        scope_id: None,
    };

    let local_address = SerializableP3IpSocketAddress {
        port: 4321,
        ..remote_address.clone()
    };

    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesUdpSocketBind>(
        super::HostRequestP3SocketsBind {
            local_address: local_address.clone(),
        },
        super::HostResponseP3SocketsBind {
            result: Ok(local_address.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesUdpSocketConnect>(
        HostRequestP3SocketsConnect {
            remote_address: remote_address.clone(),
        },
        super::HostResponseP3SocketsUdpConnect {
            result: Err(SerializableP3SocketErrorCode::InvalidArgument),
            endpoint: Some(SerializableP3UdpEndpoint::Bound(local_address)),
            disconnected: true,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesUdpSocketSend>(
        HostRequestP3SocketsUdpSend {
            remote_address: Some(remote_address.clone()),
        },
        HostResponseP3SocketsUdpSend {
            result: Err(SerializableP3SocketErrorCode::ConnectionBroken),
            endpoint: Some(SerializableP3UdpEndpoint::Lost),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesUdpSocketReceive>(
        HostRequestNoInput {},
        HostResponseP3SocketsUdpReceive {
            result: Ok(SerializableP3UdpDatagram {
                data: b"incoming udp bytes".to_vec(),
                remote_address: remote_address.clone(),
            }),
            endpoint: None,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3SocketsTypesUdpSocketDisconnect>(
        HostRequestNoInput {},
        super::HostResponseP3SocketsUdpDisconnect {
            result: Ok(()),
            local_address: Some(remote_address),
        },
    );
}

#[test]
fn p3_http_client_send_host_payload_pairs_roundtrip() {
    let request = SerializableP3HttpClientSend {
        method: SerializableHttpMethod::Post,
        scheme: Some(SerializableP3HttpScheme::Https),
        authority: Some("example.com".to_string()),
        path_with_query: Some("/path?query=1".to_string()),
        headers: HashMap::from([(
            "x-custom".to_string(),
            vec![b"value".to_vec(), b"other".to_vec()],
        )]),
        options: Some(SerializableP3HttpRequestOptions {
            connect_timeout_nanos: Some(5_000_000_000),
            first_byte_timeout_nanos: Some(10_000_000_000),
            between_bytes_timeout_nanos: None,
        }),
        substitutions: substitution_fixture(),
    };

    assert_public_substitutions(
        HostRequestP3HttpClientSend {
            request: request.clone(),
        }
        .into(),
    );
    // Success result: response head and request-body recording state round-trip.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientSend>(
        HostRequestP3HttpClientSend {
            request: request.clone(),
        },
        HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers: SerializableResponseHeaders {
                    status: 200,
                    headers: HashMap::from([(
                        "content-type".to_string(),
                        vec![b"application/json".to_vec()],
                    )]),
                },
                recording_complete_at_end: true,
            },
        },
    );

    // Error result (blocker #2): a replayed transport/protocol ErrorCode
    // round-trips back to the guest instead of being flattened to a generic
    // failure.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientSend>(
        HostRequestP3HttpClientSend {
            request: request.clone(),
        },
        HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::HttpError(
                SerializableHttpErrorCode::ConnectionRefused,
            ),
        },
    );

    // Empty/None edge cases on the request head and an error-code variant
    // carrying a payload, to exercise the nested serializable types.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientSend>(
        HostRequestP3HttpClientSend {
            request: SerializableP3HttpClientSend {
                method: SerializableHttpMethod::Other("LINK".to_string()),
                scheme: Some(SerializableP3HttpScheme::Other("foo".to_string())),
                authority: None,
                path_with_query: None,
                headers: HashMap::new(),
                options: None,
                substitutions: Vec::new(),
            },
        },
        HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::HttpError(
                SerializableHttpErrorCode::InternalError(Some("boom".to_string())),
            ),
        },
    );
}

#[test]
fn p3_http_client_consume_body_host_payload_pairs_roundtrip() {
    // Clean close with trailers: the delivered trailers round-trip in the
    // parent `consume-body` terminal.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBody>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyResult {
            result: SerializableP3HttpConsumeBodyResult::Trailers(Some(HashMap::from([(
                "x-trailer".to_string(),
                vec![b"trailer-value".to_vec()],
            )]))),
        },
    );

    // Clean close without trailers.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBody>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyResult {
            result: SerializableP3HttpConsumeBodyResult::Trailers(None),
        },
    );

    // Errored body: the ErrorCode round-trips (surfaced to the guest via the
    // trailers future in p3). The partial bytes observed before the error are
    // recorded as `Data` chunks, not here.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBody>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyResult {
            result: SerializableP3HttpConsumeBodyResult::HttpError(
                SerializableHttpErrorCode::HttpResponseBodySize(Some(123)),
            ),
        },
    );
}

#[test]
fn p3_http_client_consume_body_chunk_host_payload_pairs_roundtrip() {
    // A body data chunk recorded before its bytes are delivered to the guest.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBodyChunk>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk::Data(b"a body chunk".to_vec()),
        },
    );

    // An empty data chunk still round-trips (although the implementation never
    // records empty frames).
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBodyChunk>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk::Data(Vec::new()),
        },
    );

    // The terminal marker that ends the recorded body stream.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBodyChunk>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk::End,
        },
    );

    // A pending body read cancelled by the guest before upstream bytes arrive.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientConsumeBodyChunk>(
        HostRequestNoInput {},
        HostResponseP3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk::Cancelled,
        },
    );
}

#[test]
fn p3_http_client_request_body_transmission_host_payload_pairs_roundtrip() {
    // Successful upload: the transmission future resolved `Ok(())`.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientRequestBodyTransmission>(
        HostRequestNoInput {},
        HostResponseP3HttpClientRequestBodyTransmission { result: Ok(()) },
    );

    // Mid-body network failure (the G8 case): the transport `ErrorCode`
    // observed by the live upload round-trips so replay delivers the same
    // error to the guest instead of `Ok(())`.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientRequestBodyTransmission>(
        HostRequestNoInput {},
        HostResponseP3HttpClientRequestBodyTransmission {
            result: Err(SerializableHttpErrorCode::ConnectionTerminated),
        },
    );

    // Deterministic body-validation failure with a payload (content-length
    // mismatch), exercising a payload-carrying error variant.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientRequestBodyTransmission>(
        HostRequestNoInput {},
        HostResponseP3HttpClientRequestBodyTransmission {
            result: Err(SerializableHttpErrorCode::HttpRequestBodySize(Some(1024))),
        },
    );
}

#[test]
fn p3_http_client_send_recorded_request_body_result_roundtrips() {
    let request = HostRequestP3HttpClientSend {
        request: SerializableP3HttpClientSend {
            method: SerializableHttpMethod::Post,
            scheme: Some(SerializableP3HttpScheme::Https),
            authority: Some("example.com".to_string()),
            path_with_query: Some("/upload".to_string()),
            headers: HashMap::new(),
            options: None,
            substitutions: Vec::new(),
        },
    };

    // Recording reached its terminal frame before the send's End was appended:
    // replay can trust the recorded frames as the complete request body.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientSend>(
        request.clone(),
        HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers: SerializableResponseHeaders {
                    status: 201,
                    headers: HashMap::from([("etag".to_string(), vec![b"\"abc\"".to_vec()])]),
                },
                recording_complete_at_end: true,
            },
        },
    );

    // The request body was still streaming when End was appended: replay must
    // treat the recording as potentially truncated.
    assert_host_payload_pair_roundtrip::<host_functions::P3HttpClientSend>(
        request,
        HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers: SerializableResponseHeaders {
                    status: 200,
                    headers: HashMap::new(),
                },
                recording_complete_at_end: false,
            },
        },
    );
}

#[test]
fn p3_http_request_body_frame_host_request_roundtrips() {
    // Frames are HostStreamFrame hint payloads, not host-call pairs, so they
    // round-trip through the HostRequest binary codec directly.
    let frames = vec![
        SerializableP3HttpRequestBodyFrame::Data {
            offset: 0,
            bytes: b"first chunk".to_vec(),
        },
        SerializableP3HttpRequestBodyFrame::Data {
            offset: u64::MAX,
            bytes: Vec::new(),
        },
        SerializableP3HttpRequestBodyFrame::Trailers(None),
        SerializableP3HttpRequestBodyFrame::Trailers(Some(HashMap::from([(
            "grpc-status".to_string(),
            vec![b"0".to_vec(), b"1".to_vec()],
        )]))),
        SerializableP3HttpRequestBodyFrame::End,
        SerializableP3HttpRequestBodyFrame::Error(SerializableHttpErrorCode::ConnectionTerminated),
        SerializableP3HttpRequestBodyFrame::Error(SerializableHttpErrorCode::InternalError(Some(
            "guest body error".to_string(),
        ))),
    ];

    for frame in frames {
        let request = HostRequestP3HttpClientRequestBodyFrame {
            frame: frame.clone(),
        };
        let payload: HostRequest = request.clone().into();
        let bytes = desert_rust::serialize_to_byte_vec(&payload).unwrap();
        let roundtrip: HostRequest = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(
            HostRequestP3HttpClientRequestBodyFrame::try_from(roundtrip).unwrap(),
            request,
            "frame variant {frame:?} did not roundtrip"
        );
    }
}

#[test]
fn p3_keyvalue_cache_host_payload_pairs_roundtrip() {
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueTypesIncomingValueConsumeAsync>(
        HostRequestNoInput {},
        HostResponseP3KeyvalueIncomingValueStream {
            contents: b"incoming value bytes".to_vec(),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3BlobstoreTypesIncomingValueConsumeAsync>(
        HostRequestNoInput {},
        HostResponseP3BlobstoreIncomingValueStream {
            contents: b"incoming blob bytes".to_vec(),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheGet>(
        HostRequestKVCacheKey {
            key: "cache-key".to_string(),
        },
        HostResponseKVGet {
            result: Ok(Some(b"cached".to_vec())),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheExists>(
        HostRequestKVCacheKey {
            key: "cache-key".to_string(),
        },
        HostResponseKVDelete { result: Ok(true) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheSet>(
        HostRequestKVCacheKeyValueAndTtl {
            key: "cache-key".to_string(),
            length: 6,
            ttl_ms: Some(1_000),
        },
        HostResponseKVUnit { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheGetOrSet>(
        HostRequestKVCacheKey {
            key: "cache-key".to_string(),
        },
        HostResponseKVGet { result: Ok(None) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheDelete>(
        HostRequestKVCacheKey {
            key: "cache-key".to_string(),
        },
        HostResponseKVUnit { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3KeyvalueCacheVacancyFill>(
        HostRequestKVCacheKeyAndTtl {
            key: "cache-key".to_string(),
            ttl_ms: Some(1_000),
        },
        HostResponseKVUnit { result: Ok(()) },
    );
}

#[test]
fn p3_filesystem_host_payload_pairs_roundtrip() {
    assert_host_payload_pair_roundtrip::<host_functions::P3FilesystemTypesDescriptorStat>(
        HostRequestFileSystemPath {
            path: "/tmp/file.txt".to_string(),
        },
        HostResponseP3FileSystemStat {
            result: Ok(SerializableFileStat {
                kind: SerializableFileKind::RegularFile,
                link_count: 1,
                size: 6,
                data_access_timestamp: Some(SerializableDateTime {
                    seconds: 1,
                    nanoseconds: 2,
                }),
                data_modification_timestamp: None,
            }),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3FilesystemTypesDescriptorStatAt>(
        HostRequestFileSystemPath {
            path: "/tmp/missing.txt".to_string(),
        },
        HostResponseP3FileSystemStat {
            result: Err(SerializableP3FileSystemError::ErrorCode(
                SerializableP3FsErrorCode::NoEntry,
            )),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3FilesystemTypesDescriptorWriteViaStream>(
        HostRequestNoInput {},
        HostResponseP3FileSystemWriteAdmission { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::P3FilesystemTypesDescriptorAppendViaStream>(
        HostRequestNoInput {},
        HostResponseP3FileSystemWriteAdmission {
            result: Err(SerializableP3FileSystemError::ErrorCode(
                SerializableP3FsErrorCode::NotPermitted,
            )),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::FilesystemPermissionCheck>(
        HostRequestFileSystemPermissionCheck {
            requests: vec![
                ("delete".to_string(), "/source.txt".to_string()),
                ("write".to_string(), "/target.txt".to_string()),
            ],
        },
        HostResponsePermissionCheck {
            result: Err("The permission target is not allowed".to_string()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsTcpConnectPermissionCheck>(
        HostRequestSocketsTcpConnectPermissionCheck {
            address: "127.0.0.1:9".to_string(),
        },
        HostResponsePermissionCheck { result: Ok(()) },
    );
}

#[test]
fn p2_tcp_socket_host_payload_pairs_roundtrip() {
    use crate::model::oplog::types::SerializableSocketError;
    use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode;
    let local = SerializableP3IpSocketAddress {
        address: SerializableIpAddress::IPv4 {
            address: [127, 0, 0, 1],
        },
        port: 40123,
        flow_info: None,
        scope_id: None,
    };
    let remote = SerializableP3IpSocketAddress {
        port: 5432,
        ..local.clone()
    };
    assert_host_payload_pair_roundtrip::<host_functions::SocketsTcpStartBind>(
        super::HostRequestSocketsTcpBind {
            local_address: local.clone(),
        },
        super::HostResponseSocketsTcpBind {
            result: Ok(local.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsTcpStartConnect>(
        super::HostRequestSocketsTcpConnect {
            remote_address: remote.clone(),
        },
        super::HostResponseSocketsTcpStartConnect {
            result: Err(SerializableSocketError::from_result(Ok(
                ErrorCode::ConcurrencyConflict,
            ))),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsTcpFinishConnect>(
        HostRequestNoInput {},
        super::HostResponseSocketsTcpFinishConnect {
            result: Ok((local, remote)),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsTcpFinishConnect>(
        HostRequestNoInput {},
        super::HostResponseSocketsTcpFinishConnect {
            result: Err(SerializableSocketError::from_result(Ok(
                ErrorCode::WouldBlock,
            ))),
        },
    );
}

#[test]
fn p2_udp_socket_host_payload_pairs_roundtrip() {
    use crate::model::oplog::types::SerializableSocketError;
    use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode;
    let local = SerializableP3IpSocketAddress {
        address: SerializableIpAddress::IPv4 {
            address: [127, 0, 0, 1],
        },
        port: 40123,
        flow_info: None,
        scope_id: None,
    };
    let remote = SerializableP3IpSocketAddress {
        port: 5353,
        ..local.clone()
    };
    let reset = || SerializableSocketError::from_result(Ok(ErrorCode::ConnectionReset));
    assert_host_payload_pair_roundtrip::<host_functions::SocketsUdpStartBind>(
        super::HostRequestSocketsUdpBind {
            local_address: local.clone(),
        },
        super::HostResponseSocketsUdpBind {
            result: Ok(local.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsUdpStream>(
        super::HostRequestSocketsUdpStream {
            remote_address: Some(remote.clone()),
        },
        super::HostResponseSocketsUdpStream {
            result: Err(reset()),
            lost: false,
            local_address: Some(local.clone()),
            disconnected: true,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsUdpReceive>(
        super::HostRequestSocketsUdpReceive { max_results: 16 },
        super::HostResponseSocketsUdpReceive {
            result: Ok(vec![SerializableP3UdpDatagram {
                data: b"incoming".to_vec(),
                remote_address: remote.clone(),
            }]),
            lost: false,
            local_address: Some(local.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsUdpCheckSend>(
        HostRequestNoInput {},
        super::HostResponseSocketsUdpCheckSend {
            result: Ok(16),
            lost: false,
            local_address: None,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::SocketsUdpSend>(
        super::HostRequestSocketsUdpSend {
            remote_addresses: vec![Some(remote), None],
        },
        super::HostResponseSocketsUdpSend {
            result: Ok(2),
            lost: false,
            local_address: Some(local),
        },
    );
}

fn assert_host_payload_pair_roundtrip<Pair>(request: Pair::Req, response: Pair::Resp)
where
    Pair: HostPayloadPair,
    Pair::Req: Clone + std::fmt::Debug + PartialEq + TryFrom<HostRequest, Error = String>,
    Pair::Resp: Clone + std::fmt::Debug + PartialEq,
{
    let request_payload: HostRequest = request.clone().into();
    let request_bytes = desert_rust::serialize_to_byte_vec(&request_payload).unwrap();
    let request_roundtrip: HostRequest = desert_rust::deserialize(&request_bytes).unwrap();
    assert_eq!(Pair::Req::try_from(request_roundtrip).unwrap(), request);

    let response_payload: HostResponse = response.clone().into();
    let response_bytes = desert_rust::serialize_to_byte_vec(&response_payload).unwrap();
    let response_roundtrip: HostResponse = desert_rust::deserialize(&response_bytes).unwrap();
    assert_eq!(Pair::Resp::try_from(response_roundtrip).unwrap(), response);

    let function_name_bytes =
        desert_rust::serialize_to_byte_vec(&Pair::HOST_FUNCTION_NAME).unwrap();
    let function_name_roundtrip: host_functions::HostFunctionName =
        desert_rust::deserialize(&function_name_bytes).unwrap();
    assert_eq!(function_name_roundtrip, Pair::HOST_FUNCTION_NAME);
}

#[test]
fn get_agents_page_preserves_opaque_cursor_in_durable_payload() {
    let cursor = ScanCursor::new("gsc1_recorded-token_雪".to_string());
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiGetAgents>(
        HostRequestGolemApiGetAgents {
            agent_type_name: AgentTypeName("Counter".to_string()),
        },
        HostResponseGolemApiAgents {
            result: Ok((Some(cursor), Vec::new())),
        },
    );
}

#[test]
fn cli_environment_host_payload_pair_roundtrips() {
    let environment = vec![
        ("PUBLIC_URL".to_string(), "https://example.com".to_string()),
        ("REGION".to_string(), "eu-west".to_string()),
    ];
    assert_host_payload_pair_roundtrip::<host_functions::WasiCliEnvironmentGetEnvironment>(
        HostRequestCliEnvironmentGetEnvironment {
            environment: environment.clone(),
        },
        HostResponseCliEnvironmentGetEnvironment { environment },
    );
}

#[test]
fn durable_rpc_create_outcomes_roundtrip() {
    use crate::model::oplog::{HostRequestGolemRpcCreate, HostResponseGolemRpcCreate};

    for result in [
        Ok(AgentFingerprint(uuid::Uuid::from_u128(42))),
        Err(SerializableRpcError::RemoteInternalError {
            details: "constructor rejected child".to_string(),
        }),
        Err(SerializableRpcError::Denied {
            details: "whole-agent invocation required".to_string(),
        }),
    ] {
        assert_host_payload_pair_roundtrip::<host_functions::GolemRpcWasmRpcUpsert>(
            HostRequestGolemRpcCreate {
                remote_agent_id: AgentId::from_parts(7, 4),
            },
            HostResponseGolemRpcCreate {
                result,
                target_environment_id: EnvironmentId::new(),
            },
        );
    }
}

#[test]
fn durable_rpc_preparation_payload_pair_roundtrips() {
    assert_host_payload_pair_roundtrip::<host_functions::GolemRpcWasmRpcPrepareInvocation>(
        super::HostRequestGolemRpcPrepareInvocation {
            invocation_start_index: crate::model::OplogIndex::from_u64(42),
            remote_agent_id: AgentId::from_parts(7, 1),
            method_name: "run".to_string(),
            request_key: crate::model::InvocationRequestKey::Internal(IdempotencyKey::from(
                "child",
            )),
        },
        super::HostResponseGolemRpcPrepareInvocation {
            result: Ok(AgentFingerprint(uuid::Uuid::from_u128(43))),
        },
    );
}

#[test]
fn tool_response_secret_hold_admission_payload_pair_roundtrips() {
    let value = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
        SchemaValue::Tuple {
            elements: Vec::new(),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolResponseSecretHoldAdmission>(
        HostRequestGolemToolResponseSecretHoldAdmission { value },
        HostResponseGolemToolResponseSecretHoldAdmission { admitted: false },
    );
}

#[test]
fn tool_await_invoke_results_payload_pair_roundtrips() {
    use crate::model::oplog::{
        HostRequestGolemToolAwaitInvokeResults, HostResponseGolemToolAwaitInvokeResults,
    };
    assert_eq!(
        host_functions::GolemToolAwaitInvokeResults::FQFN,
        "golem::tool::internal::await-invoke-results"
    );
    // Not sorted: the recorded order is the order of the awaited futures.
    let request = HostRequestGolemToolAwaitInvokeResults {
        invocations: vec![
            OplogIndex::from_u64(61),
            OplogIndex::from_u64(7),
            OplogIndex::from_u64(4_294_967_296),
        ],
    };
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolAwaitInvokeResults>(
        request.clone(),
        HostResponseGolemToolAwaitInvokeResults {},
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolAwaitInvokeResults>(
        request,
        HostResponseGolemToolAwaitInvokeResults {},
    );
}

#[test]
fn prepared_revert_payload_pair_roundtrips() {
    let agent_id = AgentId::from_parts(7, 5);
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiRevertWorker>(
        HostRequestGolemApiRevertAgent {
            agent_id,
            target: RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 2,
            }),
            resolved_revert: Some(ResolvedRevert {
                last_oplog_index: OplogIndex::from_u64(42),
            }),
        },
        HostResponseGolemApiUnit { result: Ok(()) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiRevertWorker>(
        HostRequestGolemApiRevertAgent {
            agent_id,
            target: RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::from_u64(42),
            }),
            resolved_revert: None,
        },
        HostResponseGolemApiUnit { result: Ok(()) },
    );
}

#[test]
fn external_durable_stream_payloads_preserve_checkpoints_and_producer_identity() {
    use super::external_durable_stream::*;
    use super::{
        HostRequestDurableStreamAppend, HostRequestDurableStreamRead,
        HostRequestDurableStreamReaderNew, HostRequestDurableStreamWriterNew,
        HostResponseDurableStreamAppend, HostResponseDurableStreamRead,
        HostResponseDurableStreamResource,
    };
    use crate::schema::schema_value::SecretValuePayload;

    let auth = Some(DurableStreamAuth {
        secret: SecretValuePayload {
            secret_id: uuid::Uuid::from_u128(37),
            environment_id: uuid::Uuid::from_u128(38).into(),
            owner: golem_schema::schema::schema_value::SecretOwner::Environment,
            config_key: Some(vec!["external".to_string(), "credential".to_string()]),
            resolved_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
            category: None,
        },
        revision: Ok(crate::model::agent_secret::AgentSecretRevision::INITIAL),
    });
    let reader = HostRequestDurableStreamReaderNew {
        options: DurableStreamReaderOptions {
            url: "https://streams.example/data".to_string(),
            mode: DurableStreamMode::Bytes,
            timeout_ms: 7123,
        },
        auth: auth.clone(),
    };
    let reader_id = reader.options.resource_id(reader.auth.as_ref()).unwrap();
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemAgentDurableStreamReaderNew>(
        reader.clone(),
        HostResponseDurableStreamResource {
            resource_id: reader_id.clone(),
        },
    );
    let bytes = desert_rust::serialize_to_byte_vec(&HostRequest::from(reader.clone())).unwrap();
    assert_eq!(
        desert_rust::deserialize::<HostRequest>(&bytes).unwrap(),
        reader.clone().into()
    );
    let mut refused_reader = reader.clone();
    refused_reader.auth.as_mut().unwrap().revision = Err(DurableStreamError::new(
        DurableStreamErrorKind::PermissionDenied,
        "Durable stream access denied",
    ));
    let refused_id = refused_reader
        .options
        .resource_id(refused_reader.auth.as_ref())
        .unwrap();
    assert_ne!(refused_id, reader_id);
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemAgentDurableStreamReaderNew>(
        refused_reader,
        HostResponseDurableStreamResource {
            resource_id: refused_id,
        },
    );
    let read = HostRequestDurableStreamRead {
        resource_id: reader_id,
        options: reader.options,
        auth: reader.auth,
        substitutions: substitution_fixture(),
        checkpoint: DurableStreamCheckpoint {
            offset: "opaque-17".to_string(),
            cursor: Some("cursor-23".to_string()),
        },
        transport: DurableStreamTransport::LongPoll,
        content_type: Some("application/octet-stream".to_string()),
    };
    assert_public_substitutions(read.clone().into());
    let response = HostResponseDurableStreamRead {
        result: Ok(DurableStreamBatch {
            payload: vec![0, 255, 19, 7],
            content_type: "application/octet-stream".to_string(),
            next: DurableStreamCheckpoint {
                offset: "opaque-19".to_string(),
                cursor: Some("cursor-31".to_string()),
            },
            up_to_date: true,
            closed: false,
        }),
    };
    let bytes = desert_rust::serialize_to_byte_vec(&HostRequest::from(read.clone())).unwrap();
    let decoded: HostRequest = desert_rust::deserialize(&bytes).unwrap();
    assert_eq!(decoded, HostRequest::from(read.clone()));
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemAgentDurableStreamReaderRead>(
        read, response,
    );

    let writer = HostRequestDurableStreamWriterNew {
        options: DurableStreamWriterOptions {
            url: "https://streams.example/data".to_string(),
            content_type: "application/json".to_string(),
            producer_id: "writer-1".to_string(),
            producer_epoch: 13,
            timeout_ms: 8111,
        },
        auth,
    };
    let writer_id = writer.options.resource_id(writer.auth.as_ref()).unwrap();
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemAgentDurableStreamWriterNew>(
        writer.clone(),
        HostResponseDurableStreamResource {
            resource_id: writer_id.clone(),
        },
    );
    let bytes = desert_rust::serialize_to_byte_vec(&HostRequest::from(writer.clone())).unwrap();
    assert_eq!(
        desert_rust::deserialize::<HostRequest>(&bytes).unwrap(),
        writer.clone().into()
    );
    let append = HostRequestDurableStreamAppend {
        resource_id: writer_id,
        options: writer.options,
        auth: writer.auth,
        substitutions: substitution_fixture(),
        payload: DurableStreamAppendPayload::Json(vec![
            "[7,3]".to_string(),
            "9007199254740993".to_string(),
        ]),
        sequence: 17,
        close: true,
    };
    assert_public_substitutions(append.clone().into());
    let mut error = DurableStreamError::new(DurableStreamErrorKind::Fenced, "Producer fenced");
    error.producer_epoch = Some(19);
    error.expected_sequence = Some(23);
    error.retry_after_ms = Some(9123);
    let response = HostResponseDurableStreamAppend { result: Err(error) };
    let bytes = desert_rust::serialize_to_byte_vec(&HostRequest::from(append.clone())).unwrap();
    let decoded: HostRequest = desert_rust::deserialize(&bytes).unwrap();
    assert_eq!(decoded, HostRequest::from(append.clone()));
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemAgentDurableStreamWriterAppend>(
        append, response,
    );
}

#[test]
fn external_durable_stream_resource_identity_covers_descriptor_and_pinned_credential() {
    use super::external_durable_stream::*;
    use crate::schema::schema_value::SecretValuePayload;

    let reader = DurableStreamReaderOptions {
        url: "https://streams.example/a".into(),
        mode: DurableStreamMode::Json,
        timeout_ms: 7123,
    };
    let auth = SecretValuePayload {
        secret_id: uuid::Uuid::from_u128(37),
        environment_id: uuid::Uuid::from_u128(38).into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: Some(vec!["external".into(), "credential".into()]),
        resolved_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
        category: Some("streams".into()),
    };
    let descriptor = DurableStreamAuth {
        secret: auth.clone(),
        revision: Ok(crate::model::agent_secret::AgentSecretRevision::INITIAL),
    };
    let id = reader.resource_id(Some(&descriptor)).unwrap();
    let mut reconstructed_auth = descriptor.clone();
    reconstructed_auth.secret.resolved_at += jiff::SignedDuration::from_secs(123);
    assert_eq!(reader.resource_id(Some(&reconstructed_auth)).unwrap(), id);
    assert_ne!(reader.resource_id(None).unwrap(), id);
    reconstructed_auth.revision = Ok(crate::model::agent_secret::AgentSecretRevision::INITIAL
        .next()
        .unwrap());
    assert_ne!(reader.resource_id(Some(&reconstructed_auth)).unwrap(), id);
    reconstructed_auth.revision = Err(DurableStreamError::new(
        DurableStreamErrorKind::Unavailable,
        "unavailable",
    ));
    assert_ne!(reader.resource_id(Some(&reconstructed_auth)).unwrap(), id);
    for altered in [
        SecretValuePayload {
            environment_id: uuid::Uuid::from_u128(39).into(),
            ..auth.clone()
        },
        SecretValuePayload {
            owner: golem_schema::schema::schema_value::SecretOwner::Tool {
                tool_name: "other".into(),
            },
            ..auth.clone()
        },
        SecretValuePayload {
            secret_id: uuid::Uuid::from_u128(38),
            ..auth.clone()
        },
        SecretValuePayload {
            config_key: Some(vec!["other".into()]),
            ..auth.clone()
        },
        SecretValuePayload {
            category: None,
            ..auth.clone()
        },
    ] {
        let altered = DurableStreamAuth {
            secret: altered,
            ..descriptor.clone()
        };
        assert_ne!(reader.resource_id(Some(&altered)).unwrap(), id);
    }
    for altered in [
        DurableStreamReaderOptions {
            url: "https://streams.example/b".into(),
            ..reader.clone()
        },
        DurableStreamReaderOptions {
            mode: DurableStreamMode::Bytes,
            ..reader.clone()
        },
        DurableStreamReaderOptions {
            timeout_ms: 7124,
            ..reader.clone()
        },
    ] {
        assert_ne!(altered.resource_id(Some(&descriptor)).unwrap(), id);
    }
    let writer = DurableStreamWriterOptions {
        url: reader.url,
        content_type: "application/json".into(),
        producer_id: "writer-1".into(),
        producer_epoch: 13,
        timeout_ms: reader.timeout_ms,
    };
    let writer_id = writer.resource_id(Some(&descriptor)).unwrap();
    assert_ne!(writer_id, id);
    for altered in [
        DurableStreamWriterOptions {
            url: "https://streams.example/b".into(),
            ..writer.clone()
        },
        DurableStreamWriterOptions {
            content_type: "text/plain".into(),
            ..writer.clone()
        },
        DurableStreamWriterOptions {
            producer_id: "writer-2".into(),
            ..writer.clone()
        },
        DurableStreamWriterOptions {
            producer_epoch: 14,
            ..writer.clone()
        },
        DurableStreamWriterOptions {
            timeout_ms: 7124,
            ..writer.clone()
        },
    ] {
        assert_ne!(altered.resource_id(Some(&descriptor)).unwrap(), writer_id);
    }
}

fn assert_host_payload_pair_schema_roundtrip<Pair>(request: Pair::Req, response: Pair::Resp)
where
    Pair: HostPayloadPair,
    Pair::Req: Clone
        + std::fmt::Debug
        + PartialEq
        + TryFrom<HostRequest, Error = String>
        + IntoTypedSchemaValue,
    Pair::Resp: Clone + std::fmt::Debug + PartialEq + IntoTypedSchemaValue,
{
    let request_value = request.clone().into_typed_schema_value().unwrap();
    let request_roundtrip =
        host_functions::host_request_from_typed_schema_value(Pair::FQFN, request_value).unwrap();
    assert_eq!(Pair::Req::try_from(request_roundtrip).unwrap(), request);

    let response_value = response.clone().into_typed_schema_value().unwrap();
    let response_roundtrip =
        host_functions::host_response_from_typed_schema_value(Pair::FQFN, response_value).unwrap();
    assert_eq!(Pair::Resp::try_from(response_roundtrip).unwrap(), response);
}

fn discovered_tool(name: &str) -> DiscoveredTool {
    DiscoveredTool {
        lookup_name: name.to_string(),
        definition: Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: name.to_string(),
                    aliases: Vec::new(),
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: Vec::new(),
                    body: None,
                }],
            },
            schema: SchemaGraph::empty(),
        },
        implemented_by: ComponentId::new(),
    }
}

#[test]
fn mcp_host_payload_pairs_roundtrip() {
    use crate::model::oplog::{
        HostRequestMcpToolCall, HostRequestMcpToolPresence, HostResponseMcpToolCall,
        HostResponseMcpToolPresence,
    };
    let request = HostRequestMcpToolCall {
        input: "asymmetric tool input"
            .to_string()
            .into_typed_schema_value()
            .unwrap(),
    };
    for result in [
        Ok(br#"{"Ok":{"structuredContent":[3,7],"content":[]}}"#.to_vec()),
        Err(SerializableToolRpcError::Cancelled),
        Err(SerializableToolRpcError::RemoteInternalError(
            "reauthorization required".into(),
        )),
    ] {
        let response = HostResponseMcpToolCall { result };
        assert_host_payload_pair_roundtrip::<host_functions::McpToolCall>(
            request.clone(),
            response.clone(),
        );
        assert_host_payload_pair_schema_roundtrip::<host_functions::McpToolCall>(
            request.clone(),
            response,
        );
    }
    let request = HostRequestMcpToolPresence {
        upstream_tool_name: "Exact_Upstream.Name".into(),
    };
    for result in [
        Ok(true),
        Ok(false),
        Err(SerializableToolRpcError::Cancelled),
    ] {
        let response = HostResponseMcpToolPresence { result };
        assert_host_payload_pair_roundtrip::<host_functions::McpToolPresence>(
            request.clone(),
            response.clone(),
        );
        assert_host_payload_pair_schema_roundtrip::<host_functions::McpToolPresence>(
            request.clone(),
            response,
        );
    }
}

#[test]
fn tool_discovery_host_payload_pairs_roundtrip() {
    let tool = discovered_tool("dynamic-grep");
    let revision = DeploymentRevision::try_from(17_u64).unwrap();
    let present = SerializableToolDiscoverySnapshot {
        deployment_revision: Some(revision.get()),
        dynamic_tools: vec![
            SerializableMcpImportDiscovery {
                import_index: 0,
                tools: SerializableDiscoveredTools::default(),
                exclusions: vec![("invalid".into(), "unsupported schema".into())],
            },
            SerializableMcpImportDiscovery {
                import_index: 1,
                tools: SerializableDiscoveredTools(vec![tool.clone()]),
                exclusions: Vec::new(),
            },
        ],
    };
    let absent = SerializableToolDiscoverySnapshot {
        deployment_revision: None,
        dynamic_tools: Vec::new(),
    };
    let empty_present = SerializableToolDiscoverySnapshot {
        deployment_revision: Some(revision.get()),
        dynamic_tools: Vec::new(),
    };

    assert_host_payload_pair_roundtrip::<host_functions::GolemToolGetAllTools>(
        HostRequestNoInput {},
        HostResponseGolemToolTools {
            result: Ok(present.clone()),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolGetAllTools>(
        HostRequestNoInput {},
        HostResponseGolemToolTools {
            result: Ok(empty_present.clone()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolGetAllTools>(
        HostRequestNoInput {},
        HostResponseGolemToolTools {
            result: Err("registry unavailable".to_string()),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolGetAllTools>(
        HostRequestNoInput {},
        HostResponseGolemToolTools {
            result: Err("registry unavailable".to_string()),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "grep".to_string(),
        },
        HostResponseGolemToolTool {
            result: Ok(present.clone()),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "grep".to_string(),
        },
        HostResponseGolemToolTool {
            result: Ok(present),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "missing".to_string(),
        },
        HostResponseGolemToolTool {
            result: Ok(absent.clone()),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "missing".to_string(),
        },
        HostResponseGolemToolTool { result: Ok(absent) },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "grep".to_string(),
        },
        HostResponseGolemToolTool {
            result: Err("registry unavailable".to_string()),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolGetTool>(
        HostRequestGolemToolGetTool {
            name: "grep".to_string(),
        },
        HostResponseGolemToolTool {
            result: Err("registry unavailable".to_string()),
        },
    );
}

#[test]
fn tool_invocation_host_payload_pairs_roundtrip() {
    let input = "needle".to_string().into_typed_schema_value().unwrap();
    let request = HostRequestGolemToolInvoke {
        tool_name: "grep".to_string(),
        command_path: vec!["files".to_string(), "search".to_string()],
        args: vec!["--ignore-case".to_string(), "needle".to_string()],
        input: input.clone(),
        has_stdin: true,
        ancestors: Default::default(),
    };
    let response = HostResponseGolemToolInvokeResult {
        result: Ok(SerializableToolInvocationResult {
            result: Some(Box::new(
                "match".to_string().into_typed_schema_value().unwrap(),
            )),
        }),
    };
    let scheduled = super::HostRequestGolemToolSchedule {
        invocation: HostRequestGolemToolInvoke {
            has_stdin: false,
            ..request.clone()
        },
        scheduled_time: SerializableDateTime {
            seconds: 123,
            nanoseconds: 456,
        },
    };
    let accepted = super::HostResponseGolemToolInvocationAccepted {
        result: Err(super::SerializableRpcError::ReentrantCall {
            details: "the caller occupies the target".to_string(),
        }),
    };
    let mut triggered = request.clone();
    triggered.ancestors = [
        (
            AgentId::from_parts(7, 3),
            crate::base_model::AncestorInvocation::Invocation(crate::model::InvocationId(
                uuid::Uuid::from_u128(4),
            )),
        ),
        (
            AgentId::from_parts(7, 3),
            crate::base_model::AncestorInvocation::AgentWork,
        ),
    ]
    .into_iter()
    .collect();
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolRpcTrigger>(
        triggered,
        accepted.clone(),
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolRpcSchedule>(
        scheduled.clone(),
        accepted.clone(),
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolRpcSchedule>(
        scheduled, accepted,
    );

    assert_host_payload_pair_roundtrip::<host_functions::GolemToolRpcInvokeAndAwait>(
        request.clone(),
        response.clone(),
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolRpcInvokeAndAwait>(
        request.clone(),
        response,
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolRpcInvokeAndAwait>(
        request.clone(),
        HostResponseGolemToolInvokeResult {
            result: Err(SerializableToolRpcError::RemoteToolError(Box::new(
                SerializableToolError::InvalidCommandPath(vec!["missing".to_string()]),
            ))),
        },
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolRpcInvokeAndAwait>(
        request,
        HostResponseGolemToolInvokeResult {
            result: Err(SerializableToolRpcError::Denied(
                "tool invocation denied".to_string(),
            )),
        },
    );
}

#[test]
fn tool_predispatch_rejection_payload_roundtrips_with_selected_error() {
    let error = SerializableToolRpcError::RemoteToolError(Box::new(
        SerializableToolError::InvalidInput("malformed typed value".to_string()),
    ));
    let terminal = SerializableToolOperationTerminal {
        body_execution: SerializableEntityBodyExecution::Skipped,
        result: Err(error.clone()).into(),
        admission_refusal: None,
    };
    let request = HostRequestGolemToolInvocationRejected {
        attempt_ordinal: 11,
        tool_name: "grep".to_string(),
        command_path: vec!["files".to_string(), "search".to_string()],
        input: None,
        input_decode_failure: Some(ToolInputDecodeFailure::InvalidSchemaValue),
        has_stdin: true,
        has_stdout: false,
        has_stderr: true,
        call_mode: EntityCallMode::Asynchronous,
        error,
    };
    let response = HostResponseEntityInvocation {
        result: Ok(terminal.into_typed_schema_value().unwrap()),
    };
    assert_host_payload_pair_roundtrip::<host_functions::GolemToolInvocationRejected>(
        request.clone(),
        response.clone(),
    );
    assert_host_payload_pair_schema_roundtrip::<host_functions::GolemToolInvocationRejected>(
        request, response,
    );
}

#[test]
fn named_custom_tool_error_payload_roundtrips() {
    let payload = ().into_typed_schema_value().unwrap();
    let error = SerializableToolRpcError::RemoteToolError(Box::new(
        SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
            name: "not-found".to_string(),
            payload,
        })),
    ));
    let request = HostRequestGolemToolInvocationRejected {
        attempt_ordinal: 1,
        tool_name: "grep".to_string(),
        command_path: Vec::new(),
        input: None,
        input_decode_failure: None,
        has_stdin: false,
        has_stdout: false,
        has_stderr: false,
        call_mode: EntityCallMode::Synchronous,
        error: error.clone(),
    };
    let response = HostResponseEntityInvocation {
        result: Ok(SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: Err(error).into(),
            admission_refusal: None,
        }
        .into_typed_schema_value()
        .unwrap()),
    };

    assert_host_payload_pair_roundtrip::<host_functions::GolemToolInvocationRejected>(
        request, response,
    );
}

#[test]
fn tool_operation_terminal_is_schema_native_and_excludes_output_attachments() {
    use crate::base_model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamBindingRecord, StreamConsumerObservation,
        StreamRecordReference, StreamRegistrationInvocation,
    };
    use crate::base_model::oplog::attachment::{
        ByteStreamCloseCause, ByteStreamFailure, ToolAttachmentId, ToolAttachmentSlot,
        ToolAttachmentTerminal,
    };
    use crate::model::oplog::payload::types::SerializableToolPositionalRequest;

    let terminal = SerializableToolOperationTerminal {
        admission_refusal: None,
        body_execution: SerializableEntityBodyExecution::Skipped,
        result: Err(SerializableToolRpcError::ResourceExhausted(
            "max_tool_attachment_bytes".to_string(),
        ))
        .into(),
    };
    let typed = terminal.clone().into_typed_schema_value().unwrap();
    let decoded = SerializableToolOperationTerminal::from_value(typed.value()).unwrap();

    assert_eq!(decoded, terminal);
    let success = SerializableToolOperationTerminal {
        admission_refusal: None,
        body_execution: SerializableEntityBodyExecution::Executed,
        result: Ok(SerializableToolStructuredResult { result: None }).into(),
    };
    assert_eq!(
        SerializableToolOperationTerminal::from_value(
            success.clone().into_typed_schema_value().unwrap().value(),
        )
        .unwrap(),
        success
    );
    for refusal in [
        SerializableToolAdmissionRefusal::BeforeStart {
            initiating_function: "golem:tool/host::finish".to_string(),
            claim: vec![3, 7, 11],
        },
        SerializableToolAdmissionRefusal::AtRecordedOplogEntry { index: 37 },
        SerializableToolAdmissionRefusal::BeforePositional {
            request: SerializableToolPositionalRequest::RemoveRetryPolicy,
        },
        SerializableToolAdmissionRefusal::BeforeInputRead {
            session: StreamRegistrationInvocation::Local(
                uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543212).into(),
            ),
            binding: Box::new(StreamBindingRecord {
                transport_stream_id: 7,
                source: StreamRecordReference::Local(LocalStreamId(
                    crate::base_model::OplogIndex::from_u64(19),
                )),
                role: SessionStreamRole::ToolStdin,
            }),
            consumer_read_ordinal: 11,
            observation: StreamConsumerObservation::Guest {
                parent_start_index: Some(crate::base_model::OplogIndex::from_u64(23)),
                invocation: None,
            },
        },
        SerializableToolAdmissionRefusal::BeforeAttachmentDisposal {
            attachment: ToolAttachmentId {
                creation_start: crate::base_model::OplogIndex::from_u64(29),
                slot: ToolAttachmentSlot::Output,
            },
            terminal: ToolAttachmentTerminal::Application(ByteStreamCloseCause::Failed(
                ByteStreamFailure::Abandoned,
            )),
        },
    ] {
        let mut terminal = success.clone();
        terminal.admission_refusal = Some(refusal);
        assert_eq!(
            SerializableToolOperationTerminal::from_value(
                terminal.clone().into_typed_schema_value().unwrap().value(),
            )
            .unwrap(),
            terminal,
        );
        assert_eq!(
            golem_common::serialization::deserialize::<SerializableToolOperationTerminal>(
                &golem_common::serialization::serialize(&terminal).unwrap(),
            )
            .unwrap(),
            terminal,
        );
    }

    let structured = "structured result"
        .to_string()
        .into_typed_schema_value()
        .unwrap();
    let success = SerializableToolOperationTerminal {
        admission_refusal: None,
        body_execution: SerializableEntityBodyExecution::Executed,
        result: Ok(SerializableToolStructuredResult {
            result: Some(SerializableToolResultValue::from_typed(&structured).unwrap()),
        })
        .into(),
    };
    let typed = success.into_typed_schema_value().unwrap();
    let decoded = SerializableToolOperationTerminal::from_value(typed.value()).unwrap();
    let decoded = decoded
        .result
        .into_inline()
        .unwrap()
        .unwrap()
        .result
        .unwrap()
        .into_typed()
        .unwrap();
    assert_eq!(decoded, structured);
}

#[test]
fn appended_tool_rpc_error_cases_preserve_legacy_discriminants() {
    #[derive(Clone, Debug, PartialEq, desert_rust::BinaryCodec)]
    #[desert(evolution())]
    enum LegacyToolRpcError {
        ProtocolError(String),
        Denied(String),
        NotFound(String),
        RemoteInternalError(String),
        RemoteToolError(Box<SerializableToolError>),
    }

    let legacy = [
        (
            LegacyToolRpcError::ProtocolError("protocol".to_string()),
            SerializableToolRpcError::ProtocolError("protocol".to_string()),
        ),
        (
            LegacyToolRpcError::Denied("denied".to_string()),
            SerializableToolRpcError::Denied("denied".to_string()),
        ),
        (
            LegacyToolRpcError::NotFound("missing".to_string()),
            SerializableToolRpcError::NotFound("missing".to_string()),
        ),
        (
            LegacyToolRpcError::RemoteInternalError("failed".to_string()),
            SerializableToolRpcError::RemoteInternalError("failed".to_string()),
        ),
        (
            LegacyToolRpcError::RemoteToolError(Box::new(SerializableToolError::InvalidInput(
                "bad".to_string(),
            ))),
            SerializableToolRpcError::RemoteToolError(Box::new(
                SerializableToolError::InvalidInput("bad".to_string()),
            )),
        ),
    ];

    for (legacy, current) in legacy {
        assert_eq!(
            desert_rust::serialize_to_byte_vec(&legacy).unwrap(),
            desert_rust::serialize_to_byte_vec(&current).unwrap()
        );
    }
}

#[test]
fn durable_oplog_read_payload_pairs_roundtrip() {
    let agent_id = AgentId::from_parts(7, 6);
    let revision = ComponentRevision::try_from(7_u64).unwrap();
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiGetOplogNext>(
        HostRequestGolemApiOplogRead {
            agent_id,
            next_oplog_index: OplogIndex::from_u64(41),
            query: None,
            page_size: 100,
            current_component_revision: None,
        },
        HostResponseGolemApiOplogChunk {
            result: Err("permission denied".to_string()),
            next_oplog_index: OplogIndex::from_u64(41),
            current_component_revision: revision,
            last_oplog_index: None,
            fingerprint: None,
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiSearchOplogNext>(
        HostRequestGolemApiOplogRead {
            agent_id,
            next_oplog_index: OplogIndex::from_u64(42),
            query: Some("function = 'run'".to_string()),
            page_size: 100,
            current_component_revision: Some(revision),
        },
        HostResponseGolemApiOplogChunk {
            result: Ok(Some(vec![1, 2, 3])),
            next_oplog_index: OplogIndex::from_u64(99),
            current_component_revision: revision,
            last_oplog_index: Some(OplogIndex::from_u64(250)),
            fingerprint: Some(crate::model::AgentFingerprint(uuid::Uuid::from_u128(250))),
        },
    );
    assert_host_payload_pair_roundtrip::<host_functions::GolemApiEnrichOplogEntries>(
        HostRequestGolemApiOplogEnrich {
            environment_id: EnvironmentId::new(),
            agent_id,
            entries: vec![(3, vec![1, 2]), (8, vec![3, 4])],
            component_revision: revision.into(),
        },
        HostResponseGolemApiOplogEntries {
            result: Ok(vec![4, 5, 6]),
        },
    );
}

#[test]
fn keyvalue_host_request_binary_roundtrip() {
    let request = HostRequest::KVBucketAndKey(crate::model::oplog::HostRequestKVBucketAndKey {
        bucket: "bucket".to_string(),
        key: "key".to_string(),
    });
    let bytes = desert_rust::serialize_to_byte_vec(&request).unwrap();
    assert_eq!(
        desert_rust::deserialize::<HostRequest>(&bytes).unwrap(),
        request
    );
}

#[test]
fn p3_response_and_function_name_binary_roundtrip() {
    let response = HostResponse::P3MonotonicClockUnit(
        crate::model::oplog::HostResponseP3MonotonicClockUnit {},
    );
    let bytes = desert_rust::serialize_to_byte_vec(&response).unwrap();
    assert_eq!(
        desert_rust::deserialize::<HostResponse>(&bytes).unwrap(),
        response
    );

    let function_name = host_functions::HostFunctionName::P3HttpClientRequestBodyTransmission;
    let bytes = desert_rust::serialize_to_byte_vec(&function_name).unwrap();
    assert_eq!(
        desert_rust::deserialize::<host_functions::HostFunctionName>(&bytes).unwrap(),
        function_name
    );
}

#[test]
fn p3_http_payload_additions_p3_filesystem_stat_function_name_roundtrips_from_string() {
    let function_name = host_functions::HostFunctionName::P3FilesystemTypesDescriptorStat;
    let serialized = function_name.to_string();

    assert_eq!(
        host_functions::HostFunctionName::from(serialized.as_str()),
        function_name
    );
}

fn field_size_payload_strat() -> impl Strategy<Value = FieldSizePayload> {
    (of(".*"), of(any::<u32>())).prop_map(|(field_name, field_size)| FieldSizePayload {
        field_name,
        field_size,
    })
}

fn error_code_strat() -> impl Strategy<Value = ErrorCode> {
    prop_oneof! {
        LazyJust::new(|| ErrorCode::DnsTimeout),
        (of(".*"), of(any::<u16>())).prop_map(|(rcode, info_code)| ErrorCode::DnsError(DnsErrorPayload { rcode, info_code } )),
        LazyJust::new(|| ErrorCode::DestinationNotFound),
        LazyJust::new(|| ErrorCode::DestinationUnavailable),
        LazyJust::new(|| ErrorCode::DestinationIpProhibited),
        LazyJust::new(|| ErrorCode::DestinationIpUnroutable),
        LazyJust::new(|| ErrorCode::ConnectionRefused),
        LazyJust::new(|| ErrorCode::ConnectionTerminated),
        LazyJust::new(|| ErrorCode::ConnectionTimeout),
        LazyJust::new(|| ErrorCode::ConnectionReadTimeout),
        LazyJust::new(|| ErrorCode::ConnectionWriteTimeout),
        LazyJust::new(|| ErrorCode::ConnectionLimitReached),
        LazyJust::new(|| ErrorCode::TlsProtocolError),
        LazyJust::new(|| ErrorCode::TlsCertificateError),
        (of(any::<u8>()), of(".*")).prop_map(|(alert_id, alert_message)| ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload { alert_id, alert_message })),
        LazyJust::new(|| ErrorCode::HttpRequestDenied),
        LazyJust::new(|| ErrorCode::HttpRequestLengthRequired),
        of(any::<u64>()).prop_map(ErrorCode::HttpRequestBodySize),
        LazyJust::new(|| ErrorCode::HttpRequestMethodInvalid),
        LazyJust::new(|| ErrorCode::HttpRequestUriInvalid),
        LazyJust::new(|| ErrorCode::HttpRequestUriTooLong),
        of(any::<u32>()).prop_map(ErrorCode::HttpRequestHeaderSectionSize),
        of(field_size_payload_strat()).prop_map(ErrorCode::HttpRequestHeaderSize),
        of(any::<u32>()).prop_map(ErrorCode::HttpRequestTrailerSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpRequestTrailerSize),
        LazyJust::new(|| ErrorCode::HttpResponseIncomplete),
        of(any::<u32>()).prop_map(ErrorCode::HttpResponseHeaderSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpResponseHeaderSize),
        of(any::<u64>()).prop_map(ErrorCode::HttpResponseBodySize),
        of(any::<u32>()).prop_map(ErrorCode::HttpResponseTrailerSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpResponseTrailerSize),
        of(".*").prop_map(ErrorCode::HttpResponseTransferCoding),
        of(".*").prop_map(ErrorCode::HttpResponseContentCoding),
        LazyJust::new(|| ErrorCode::HttpResponseTimeout),
        LazyJust::new(|| ErrorCode::HttpUpgradeFailed),
        LazyJust::new(|| ErrorCode::HttpProtocolError),
        LazyJust::new(|| ErrorCode::LoopDetected),
        LazyJust::new(|| ErrorCode::ConfigurationError),
        of(".*").prop_map(ErrorCode::InternalError),
    }
}

proptest! {
    #[test]
    fn test_error_code_roundtrip(error_code in error_code_strat()) {
        let serialized: SerializableHttpErrorCode = (&error_code).into();
        let deserialized: ErrorCode = serialized.into();
        match (error_code, deserialized) {
            (ErrorCode::DnsTimeout, ErrorCode::DnsTimeout) => {}
            (ErrorCode::DnsError(a) , ErrorCode::DnsError(b) ) => {
                prop_assert_eq!(a.rcode, b.rcode);
                prop_assert_eq!(a.info_code, b.info_code);
            }
            (ErrorCode::DestinationNotFound, ErrorCode::DestinationNotFound) => {}
            (ErrorCode::DestinationUnavailable, ErrorCode::DestinationUnavailable) => {}
            (ErrorCode::DestinationIpProhibited, ErrorCode::DestinationIpProhibited) => {}
            (ErrorCode::DestinationIpUnroutable, ErrorCode::DestinationIpUnroutable) => {}
            (ErrorCode::ConnectionRefused, ErrorCode::ConnectionRefused) => {}
            (ErrorCode::ConnectionTerminated, ErrorCode::ConnectionTerminated) => {}
            (ErrorCode::ConnectionTimeout, ErrorCode::ConnectionTimeout) => {}
            (ErrorCode::ConnectionReadTimeout, ErrorCode::ConnectionReadTimeout) => {}
            (ErrorCode::ConnectionWriteTimeout, ErrorCode::ConnectionWriteTimeout) => {}
            (ErrorCode::ConnectionLimitReached, ErrorCode::ConnectionLimitReached) => {}
            (ErrorCode::TlsProtocolError, ErrorCode::TlsProtocolError) => {}
            (ErrorCode::TlsCertificateError, ErrorCode::TlsCertificateError) => {}
            (ErrorCode::TlsAlertReceived(a), ErrorCode::TlsAlertReceived(b)) => {
                prop_assert_eq!(a.alert_id, b.alert_id);
                prop_assert_eq!(a.alert_message, b.alert_message);
            }
            (ErrorCode::HttpRequestDenied, ErrorCode::HttpRequestDenied) => {}
            (ErrorCode::HttpRequestLengthRequired, ErrorCode::HttpRequestLengthRequired) => {}
            (ErrorCode::HttpRequestBodySize(a), ErrorCode::HttpRequestBodySize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestMethodInvalid, ErrorCode::HttpRequestMethodInvalid) => {}
            (ErrorCode::HttpRequestUriInvalid, ErrorCode::HttpRequestUriInvalid) => {}
            (ErrorCode::HttpRequestUriTooLong, ErrorCode::HttpRequestUriTooLong) => {}
            (ErrorCode::HttpRequestHeaderSectionSize(a), ErrorCode::HttpRequestHeaderSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestHeaderSize(a), ErrorCode::HttpRequestHeaderSize(b)) => {
                match (a, b) {
                    (Some(a), Some(b)) => {
                        prop_assert_eq!(a.field_name, b.field_name);
                        prop_assert_eq!(a.field_size, b.field_size);
                    }
                    (None, None) => {}
                    _ => prop_assert!(false)
                }
            }
            (ErrorCode::HttpRequestTrailerSectionSize(a), ErrorCode::HttpRequestTrailerSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestTrailerSize(a), ErrorCode::HttpRequestTrailerSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseIncomplete, ErrorCode::HttpResponseIncomplete) => {}
            (ErrorCode::HttpResponseHeaderSectionSize(a), ErrorCode::HttpResponseHeaderSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseHeaderSize(a), ErrorCode::HttpResponseHeaderSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseBodySize(a), ErrorCode::HttpResponseBodySize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTrailerSectionSize(a), ErrorCode::HttpResponseTrailerSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTrailerSize(a), ErrorCode::HttpResponseTrailerSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseTransferCoding(a), ErrorCode::HttpResponseTransferCoding(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseContentCoding(a), ErrorCode::HttpResponseContentCoding(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTimeout, ErrorCode::HttpResponseTimeout) => {}
            (ErrorCode::HttpUpgradeFailed, ErrorCode::HttpUpgradeFailed) => {}
            (ErrorCode::HttpProtocolError, ErrorCode::HttpProtocolError) => {}
            (ErrorCode::LoopDetected, ErrorCode::LoopDetected) => {}
            (ErrorCode::ConfigurationError, ErrorCode::ConfigurationError) => {}
            (ErrorCode::InternalError(a), ErrorCode::InternalError(b)) => {
                prop_assert_eq!(a, b);
            }
            _ => prop_assert!(false)
        }
    }

    #[test]
    fn roundtrip_span_data(value in vec(span_data_strat(), 0..10)) {
        let encoded = super::types::encode_span_data(&value);
        let decoded = super::types::decode_span_data(encoded);
        prop_assert_eq!(value, decoded);
    }

    #[test]
    fn roundtrip_ip_address_binary_serialization(value in ipaddress_strat()) {
        let serialized: SerializableIpAddress = value.into();
        let bytes = desert_rust::serialize_to_byte_vec(&serialized).unwrap();
        let deserialized: SerializableIpAddress = desert_rust::deserialize(&bytes).unwrap();
        prop_assert_eq!(serialized, deserialized);
    }

    #[test]
    fn guest_span_lifecycle_requests_roundtrip(_dummy in Just(())) {
        let resource = HostRequestGolemContextSpanResource {
            creation_index: Some(OplogIndex::from_u64(42)),
        };
        let bytes = desert_rust::serialize_to_byte_vec(&resource).unwrap();
        let decoded: HostRequestGolemContextSpanResource = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(decoded, resource);

        let attributes = HostRequestGolemContextSpanAttributes {
            creation_index: None,
            attributes: vec![(
                "key".to_string(),
                AttributeValue::String("value".to_string()),
            )],
        };
        let bytes = desert_rust::serialize_to_byte_vec(&attributes).unwrap();
        let decoded: HostRequestGolemContextSpanAttributes = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(decoded, attributes);
    }

}

#[test]
fn p2_tcp_stream_error_keeps_its_errno_and_kind_through_the_oplog() {
    use crate::model::oplog::types::SerializableTcpStreamError;

    fn replayed(error: StreamError) -> std::io::Error {
        let recorded = SerializableTcpStreamError::from_stream_error(error).unwrap();
        let bytes = desert_rust::serialize_to_byte_vec(&recorded).unwrap();
        let decoded: SerializableTcpStreamError = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(decoded, recorded);
        match StreamError::from(decoded) {
            StreamError::LastOperationFailed(error) => error.downcast::<std::io::Error>().unwrap(),
            other => panic!("expected last-operation-failed, got {other:?}"),
        }
    }

    let os = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        std::io::Error::from_raw_os_error(32),
    )));
    assert_eq!(os.raw_os_error(), Some(32));
    assert_eq!(os.kind(), std::io::ErrorKind::BrokenPipe);

    let kind = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        std::io::Error::from(std::io::ErrorKind::ConnectionReset),
    )));
    assert_eq!(kind.raw_os_error(), None);
    assert_eq!(kind.kind(), std::io::ErrorKind::ConnectionReset);

    // The native P2 TCP streams fail with a socket error code, not with an I/O error.
    let native = wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::ConnectionAborted;
    let code = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        native,
    )));
    assert_eq!(code.raw_os_error(), None);
    assert_eq!(code.kind(), std::io::ErrorKind::ConnectionAborted);
    assert_eq!(code.to_string(), native.to_string(), "the message is kept");

    // The reader fails with the Wasmtime sockets error code instead of the P2 one.
    let read = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        wasmtime_wasi::sockets::ErrorCode::ConnectionReset,
    )));
    assert_eq!(
        wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::from(&read),
        wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::ConnectionReset
    );

    // Every code that a native stream can fail with comes back as the guest's
    // `network-error-code`, which Wasmtime derives from the I/O error.
    {
        use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode;
        for code in [
            ErrorCode::AccessDenied,
            ErrorCode::NotSupported,
            ErrorCode::InvalidArgument,
            ErrorCode::OutOfMemory,
            ErrorCode::Timeout,
            ErrorCode::ConcurrencyConflict,
            ErrorCode::InvalidState,
            ErrorCode::NewSocketLimit,
            ErrorCode::AddressNotBindable,
            ErrorCode::AddressInUse,
            ErrorCode::RemoteUnreachable,
            ErrorCode::ConnectionRefused,
            ErrorCode::ConnectionReset,
            ErrorCode::ConnectionAborted,
            ErrorCode::DatagramTooLarge,
        ] {
            let error = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
                code,
            )));
            assert_eq!(ErrorCode::from(&error), code, "{code:?} through the oplog");
        }
    }

    let closed = SerializableTcpStreamError::from_stream_error(StreamError::Closed).unwrap();
    assert!(matches!(StreamError::from(closed), StreamError::Closed));
    assert!(SerializableTcpStreamError::from_stream_error(StreamError::trap("trap")).is_err());
}

#[test]
fn referring_rpc_and_tool_results_roundtrip_without_an_inline_value() {
    use super::types::{
        RecordedRpcResult, RecordedToolResult, RemoteResultReference,
        SerializableEntityBodyExecution, SerializableToolOperationTerminal,
    };
    use crate::model::durable_stream::StreamRegistrationInvocation;
    use crate::schema::{FromSchema, IntoSchema, IntoTypedSchemaValue, SchemaGraph, SchemaType};

    let reference = RemoteResultReference {
        index: crate::model::OplogIndex::from_u64(137),
        session_key: StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(991).into()),
    };
    for result in [
        RecordedRpcResult::Remote(reference.clone()),
        RecordedRpcResult::Inline(Ok(SchemaValue::String("scalar result".into()))),
        RecordedRpcResult::Inline(Err(SerializableRpcError::Denied {
            details: "denied".into(),
        })),
    ] {
        let response = super::HostResponseGolemRpcInvokeAndAwait {
            result: result.clone(),
        };
        let bytes = desert_rust::serialize_to_byte_vec(&HostResponse::from(response)).unwrap();
        let decoded: HostResponse = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(
            super::HostResponseGolemRpcInvokeAndAwait::try_from(decoded)
                .unwrap()
                .result,
            result
        );
        assert_eq!(
            RecordedRpcResult::from_value(&result.to_value()).unwrap(),
            result
        );
    }
    for custom_error in [None, Some("partial".to_string())] {
        let terminal = SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: RecordedToolResult::Remote {
                reference: reference.clone(),
                graph: SchemaGraph::anonymous(SchemaType::stream(Some(SchemaType::u32()))),
                custom_error,
            },
            admission_refusal: None,
        };
        let response = super::HostResponseEntityInvocation {
            result: Ok(terminal.clone().into_typed_schema_value().unwrap()),
        };
        let bytes = desert_rust::serialize_to_byte_vec(&HostResponse::from(response)).unwrap();
        let decoded: HostResponse = desert_rust::deserialize(&bytes).unwrap();
        let value = super::HostResponseEntityInvocation::try_from(decoded)
            .unwrap()
            .result
            .unwrap();
        assert_eq!(
            SerializableToolOperationTerminal::from_value(value.value()).unwrap(),
            terminal
        );
        assert!(terminal.result.into_inline().is_err());
    }
    let public_rpc = super::types::PublicRpcResponse {
        result: Ok(SchemaValue::String("public scalar".into())),
    }
    .into_typed_schema_value()
    .unwrap();
    let public_tool = super::types::PublicToolOperationTerminal {
        body_execution: SerializableEntityBodyExecution::Executed,
        result: Ok(super::types::SerializableToolStructuredResult { result: None }),
        admission_refusal: None,
    }
    .into_typed_schema_value()
    .unwrap();
    for (value, id, name, result_field) in [
        (
            &public_rpc,
            "golem_common.model.oplog.payload.HostResponseGolemRpcInvokeAndAwait",
            "HostResponseGolemRpcInvokeAndAwait",
            0,
        ),
        (
            &public_tool,
            "golem_common.model.oplog.payload.types.SerializableToolOperationTerminal",
            "SerializableToolOperationTerminal",
            1,
        ),
    ] {
        let definition = value
            .graph()
            .defs
            .iter()
            .find(|definition| definition.id == crate::schema::TypeId::new(id))
            .unwrap();
        assert_eq!(definition.name.as_deref(), Some(name));
        let SchemaValue::Record { fields } = value.value() else {
            panic!("public response is a record")
        };
        assert!(
            matches!(&fields[result_field], SchemaValue::Result(_)),
            "the public result must not expose the raw Inline/Remote enum"
        );
        assert!(
            !value
                .graph()
                .defs
                .iter()
                .any(
                    |definition| definition.name.as_deref() == Some("RecordedRpcResult")
                        || definition.name.as_deref() == Some("RecordedToolResult")
                )
        );
    }
}
