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

use golem_common::model::oplog::{
    OplogEnrichmentEntry, OplogEntry, OplogPayload, PublicOplogEntry,
};
use golem_common::model::{OplogIndex, Timestamp};
use golem_common::schema::schema_value::VariantValuePayload;
use golem_common::schema::{IntoTypedSchemaValue, SchemaValue};
use test_r::test;

#[test]
fn session_failure_binary_schema_and_raw_public_protobuf_roundtrip() {
    use golem_common::model::InterruptKind;
    use golem_common::model::durable_stream::{
        SessionFailure, StreamRegistrationInvocation, StreamSessionFinishedRecord,
        StreamSessionRecord,
    };
    use golem_common::model::oplog::DurableStreamEventSummary;
    use golem_common::model::oplog::public_oplog_entry::StreamSessionParams;
    use golem_common::schema::{FromSchema, IntoSchema};
    use golem_schema::schema::wit::{decode_typed, encode_typed};

    let timestamp: Timestamp = "2026-11-26T19:23:41.123Z".parse().unwrap();
    let causes = [
        SessionFailure::Invocation,
        SessionFailure::Interrupted(InterruptKind::Interrupt(timestamp)),
        SessionFailure::Interrupted(InterruptKind::Restart),
        SessionFailure::Interrupted(InterruptKind::Suspend(timestamp)),
        SessionFailure::Interrupted(InterruptKind::Jump),
        SessionFailure::Interrupted(InterruptKind::EntityCancellation),
        SessionFailure::Interrupted(InterruptKind::ShardLost),
        SessionFailure::Protocol("input 7 ended before item 19 — invalid frame".into()),
    ];
    // Invocation has no payload in the schema, unlike Protocol, whose text exists only here.
    assert_eq!(
        causes[0].to_value(),
        SchemaValue::Variant(VariantValuePayload {
            case: 0,
            payload: None,
        })
    );
    let precise_timestamp = "2026-11-26T19:23:41.123456789Z".parse().unwrap();
    for kind in [
        InterruptKind::Interrupt(precise_timestamp),
        InterruptKind::Suspend(precise_timestamp),
    ] {
        let original = SessionFailure::Interrupted(kind);
        assert_eq!(
            SessionFailure::from_value(&original.to_value()).unwrap(),
            original
        );
    }
    for cause in causes {
        let record = StreamSessionRecord::Finished(StreamSessionFinishedRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Local(
                golem_common::model::InvocationId::new(),
            ),
            result: Err(cause),
        });
        let bytes = golem_common::serialization::serialize(&record).unwrap();
        assert_eq!(
            golem_common::serialization::deserialize::<StreamSessionRecord>(&bytes).unwrap(),
            record
        );
        let typed = record.clone().into_typed_schema_value().unwrap();
        let wire = encode_typed(&typed).unwrap();
        let decoded = decode_typed(&wire).unwrap();
        assert_eq!(
            StreamSessionRecord::from_value(decoded.value()).unwrap(),
            record
        );

        let public = PublicOplogEntry::StreamSession(StreamSessionParams {
            timestamp,
            record: typed,
        });
        let proto: golem_api_grpc::proto::golem::worker::OplogEntry =
            public.clone().try_into().unwrap();
        assert_eq!(PublicOplogEntry::try_from(proto).unwrap(), public);
        let OplogEnrichmentEntry::Other(raw) = OplogEnrichmentEntry::try_from(public).unwrap()
        else {
            panic!("expected a stream session record");
        };
        let expected = OplogEntry::StreamSession {
            timestamp,
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(record.clone())),
            summary: DurableStreamEventSummary::session(&record),
            tool_contract: None,
        };
        assert_eq!(raw, expected);
        let raw = OplogEntry::StreamSession {
            timestamp,
            entity_parent_start_index: None,
            record: OplogPayload::SerializedInline {
                bytes,
                cached: None,
            },
            summary: DurableStreamEventSummary::session(&record),
            tool_contract: Some(OplogIndex::from_u64(7)),
        };
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            raw.clone().try_into().unwrap();
        assert_eq!(OplogEntry::try_from(proto).unwrap(), raw);
    }
}
