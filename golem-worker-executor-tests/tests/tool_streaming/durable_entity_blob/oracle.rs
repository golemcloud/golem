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
use golem_common::model::Timestamp;
use golem_common::model::caller::{ClaimVisibility, PublicCaller};
use golem_common::model::oplog::payload::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationStartedParams, CompletionDeliveredParams, EndParams, StartParams,
};
use golem_common::model::oplog::{
    AgentInitializationParameters, DurableFunctionType, PayloadId, PublicAgentEntity,
    PublicEntityInvocation, PublicEntityInvocationContext,
};
use test_r::test;

// These records exercise the comparison oracle only. They are never submitted as
// an entity admission or replay history to an executor.
fn oracle_fixture() -> OplogSnapshot {
    let timestamp = Timestamp::from(1234_u64);
    let span_id = SpanId::from_string("1").unwrap();
    let parent_id = SpanId::from_string("2").unwrap();
    let trace_id = TraceId::from_string("11111111111111111111111111111111").unwrap();
    let attributes = BTreeMap::from([
        ("agent_id".into(), AttributeValue::String("owner".into())),
        (
            "agent_parameters".into(),
            AttributeValue::String("name".into()),
        ),
        (
            "idempotency_key".into(),
            AttributeValue::String("00000000-0000-0000-0000-000000000001".into()),
        ),
        (
            "function_name".into(),
            AttributeValue::String("initialize".into()),
        ),
        (
            "name".into(),
            AttributeValue::String("invoke-exported-function".into()),
        ),
        ("agent_type".into(), AttributeValue::String("Owner".into())),
        (
            "invocation_kind".into(),
            AttributeValue::String("AgentInitialization".into()),
        ),
    ]);
    let context = vec![
        SpanData::LocalSpan {
            span_id: span_id.clone(),
            start: timestamp,
            parent_id: Some(parent_id.clone()),
            linked_context: None,
            attributes: attributes.clone(),
            inherited: false,
        },
        SpanData::ExternalSpan { span_id: parent_id },
    ];
    let input = data_value!("first", "second");
    let payload = AgentInvocationPayload::AgentInitialization {
        input: input.value().clone(),
        caller: callers::anonymous(),
        parent_invocation: None,
    };
    let key = InvocationId(uuid::Uuid::from_u128(1));
    let token = WalletVersionToken {
        wallet_id_hash: [3; 32],
        generation: 4,
    };
    let span = SpanStarted {
        span_id: SpanId::from_string("3").unwrap(),
        trace_id: trace_id.clone(),
        trace_states: vec!["trace-state".into()],
        parent_span_id: None,
        links: Vec::new(),
        started_at: timestamp,
        attributes: AttributeMap(attributes),
        kind: SpanKind::Internal,
    };
    let update = SpanAttributes {
        span_id: SpanId::from_string("3").unwrap(),
        attributes: AttributeMap(BTreeMap::from([
            ("bytes".into(), AttributeValue::String("4".into())),
            ("result".into(), AttributeValue::String("known".into())),
        ])),
    };
    let raw = vec![
        OplogEntry::AgentInvocationStarted {
            ancestors: Default::default(),
            timestamp,
            invocation_id: key,
            operation: Box::new(payload.request_operation()),
            payload: OplogPayload::Inline(Box::new(payload.clone().into_stored().1)),
            trace_id: trace_id.clone(),
            trace_states: Vec::new(),
            invocation_context: context.clone(),
            wallet_pin: Box::new(InvocationWalletPin {
                wallet_token: token.clone(),
                pinned_card_ids: Vec::new(),
                scope_card_id: None,
            }),
        },
        OplogEntry::Start {
            timestamp,
            parent_start_index: Some(record_index(0)),
            function_name: HostFunctionName::Custom("oracle-scope".into()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            denial: None,
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: Some(Box::new(span.clone())),
            creation_record: None,
            tool_contract: None,
        },
        OplogEntry::End {
            timestamp,
            start_index: record_index(1),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: Some(update.clone()),
            tool_contract: None,
        },
        OplogEntry::CompletionDelivered {
            timestamp,
            start_index: record_index(1),
        },
    ];
    let entries = vec![
        PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            ancestors: Default::default(),
            timestamp,
            invocation_id: key,
            invocation: PublicAgentInvocation::AgentInitialization(AgentInitializationParameters {
                invocation_id: key,
                constructor_parameters: input,
                trace_id,
                trace_states: Vec::new(),
                invocation_context: encode_span_data(&context),
                caller: PublicCaller::new(&callers::anonymous(), ClaimVisibility::Hidden),
                parent_invocation: None,
            }),
            wallet_pin: PublicInvocationWalletPin {
                wallet_token: token,
                scope_card_id: None,
            },
        }),
        PublicOplogEntry::Start(StartParams {
            timestamp,
            parent_start_index: Some(record_index(0)),
            function_name: "oracle-scope".into(),
            invocation_id: None,
            observational_owner: None,
            request: None,
            denial: None,
            durable_function_type: DurableFunctionType::WriteLocal.into(),
            span_started: Some(PublicSpanStarted {
                span_id: span.span_id,
                trace_id: span.trace_id,
                trace_states: span.trace_states,
                parent_span_id: span.parent_span_id,
                links: Vec::new(),
                started_at: timestamp,
                attributes: recorded_attributes(&span.attributes),
                kind: PublicSpanKind::Internal,
            }),
        }),
        PublicOplogEntry::End(EndParams {
            timestamp,
            start_index: record_index(1),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: Some(PublicSpanAttributes {
                span_id: update.span_id,
                attributes: recorded_attributes(&update.attributes),
            }),
        }),
        PublicOplogEntry::CompletionDelivered(CompletionDeliveredParams {
            timestamp,
            start_index: record_index(1),
        }),
    ];
    OplogSnapshot {
        raw,
        public: entries
            .into_iter()
            .enumerate()
            .map(|(offset, entry)| PublicOplogEntryWithIndex {
                oplog_index: record_index(offset),
                attribution: PublicOplogEntryAttribution::agent(),
                entry,
            })
            .collect(),
        payloads: vec![(
            record_index(0),
            RecordedPayload::Invocation(Box::new(payload)),
        )],
    }
}

fn oracle_public_attributes(snapshot: &mut OplogSnapshot) -> &mut Vec<PublicAttribute> {
    let PublicOplogEntry::AgentInvocationStarted(call) = &mut snapshot.public[0].entry else {
        panic!("oracle fixture invocation");
    };
    let PublicAgentInvocation::AgentInitialization(call) = &mut call.invocation else {
        panic!("oracle fixture constructor");
    };
    let PublicSpanData::LocalSpan(span) = &mut call.invocation_context[0][0] else {
        panic!("oracle fixture local span");
    };
    &mut span.attributes
}

macro_rules! oracle_negative_case {
    ($name:ident, $change:expr) => {
        #[test]
        fn $name() {
            let expected = oracle_fixture();
            assert_prefix(&expected, &expected).unwrap();
            let mut actual = expected.clone();
            let change: fn(&mut OplogSnapshot) = $change;
            change(&mut actual);
            assert!(assert_prefix(&expected, &actual).is_err());
        }
    };
}

oracle_negative_case!(oracle_rejects_reordered_invocation_attributes, |snapshot| {
    oracle_public_attributes(snapshot).rotate_left(1);
});

oracle_negative_case!(oracle_rejects_reordered_opening_attributes, |snapshot| {
    let PublicOplogEntry::Start(call) = &mut snapshot.public[1].entry else {
        unreachable!()
    };
    call.span_started.as_mut().unwrap().attributes.reverse();
});

oracle_negative_case!(oracle_rejects_reordered_update_attributes, |snapshot| {
    let PublicOplogEntry::End(call) = &mut snapshot.public[2].entry else {
        unreachable!()
    };
    call.span_attributes.as_mut().unwrap().attributes.reverse();
});

oracle_negative_case!(oracle_rejects_recorded_attribute_value_change, |snapshot| {
    let OplogEntry::AgentInvocationStarted {
        invocation_context, ..
    } = &mut snapshot.raw[0]
    else {
        unreachable!()
    };
    let SpanData::LocalSpan { attributes, .. } = &mut invocation_context[0] else {
        unreachable!()
    };
    attributes.insert(
        "agent_id".into(),
        AttributeValue::String("changed-owner".into()),
    );
    oracle_public_attributes(snapshot)
        .iter_mut()
        .find(|attribute| attribute.key == "agent_id")
        .unwrap()
        .value = PublicAttributeValue::String(StringAttributeValue {
        value: "changed-owner".into(),
    });
});

oracle_negative_case!(oracle_rejects_recorded_attribute_removal, |snapshot| {
    let OplogEntry::AgentInvocationStarted {
        invocation_context, ..
    } = &mut snapshot.raw[0]
    else {
        unreachable!()
    };
    let SpanData::LocalSpan { attributes, .. } = &mut invocation_context[0] else {
        unreachable!()
    };
    attributes.remove("agent_id");
    oracle_public_attributes(snapshot).retain(|attribute| attribute.key != "agent_id");
});

oracle_negative_case!(oracle_rejects_recorded_span_id_change, |snapshot| {
    let OplogEntry::Start { span_started, .. } = &mut snapshot.raw[1] else {
        unreachable!()
    };
    span_started.as_mut().unwrap().span_id = SpanId::from_string("9").unwrap();
    let PublicOplogEntry::Start(call) = &mut snapshot.public[1].entry else {
        unreachable!()
    };
    call.span_started.as_mut().unwrap().span_id = SpanId::from_string("9").unwrap();
});

oracle_negative_case!(oracle_rejects_recorded_timestamp_change, |snapshot| {
    let OplogEntry::AgentInvocationStarted { timestamp, .. } = &mut snapshot.raw[0] else {
        unreachable!()
    };
    *timestamp = Timestamp::from(1235_u64);
    let PublicOplogEntry::AgentInvocationStarted(call) = &mut snapshot.public[0].entry else {
        unreachable!()
    };
    call.timestamp = Timestamp::from(1235_u64);
});

oracle_negative_case!(oracle_rejects_removed_record, |snapshot| {
    snapshot.raw.pop();
    snapshot.public.pop();
});

oracle_negative_case!(oracle_rejects_reordered_records, |snapshot| {
    snapshot.raw.swap(1, 2);
    snapshot.public.swap(1, 2);
});

oracle_negative_case!(oracle_rejects_changed_root_anchor, |snapshot| {
    let OplogEntry::Start {
        parent_start_index, ..
    } = &mut snapshot.raw[1]
    else {
        unreachable!()
    };
    *parent_start_index = Some(OplogIndex::from_u64(99));
    let PublicOplogEntry::Start(call) = &mut snapshot.public[1].entry else {
        unreachable!()
    };
    call.parent_start_index = Some(OplogIndex::from_u64(99));
});

oracle_negative_case!(oracle_rejects_changed_marker, |snapshot| {
    let OplogEntry::CompletionDelivered { start_index, .. } = &mut snapshot.raw[3] else {
        unreachable!()
    };
    *start_index = record_index(0);
    let PublicOplogEntry::CompletionDelivered(call) = &mut snapshot.public[3].entry else {
        unreachable!()
    };
    call.start_index = record_index(0);
});

oracle_negative_case!(oracle_rejects_changed_hydrated_payload, |snapshot| {
    let RecordedPayload::Invocation(payload) = &mut snapshot.payloads[0].1 else {
        unreachable!()
    };
    let AgentInvocationPayload::AgentInitialization { input, .. } = payload.as_mut() else {
        unreachable!()
    };
    *input = SchemaValue::String("different payload under the same raw reference".into());
});

oracle_negative_case!(oracle_rejects_changed_payload_reference, |snapshot| {
    let OplogEntry::AgentInvocationStarted { payload, .. } = &mut snapshot.raw[0] else {
        unreachable!()
    };
    *payload = OplogPayload::SerializedInline {
        bytes: vec![1, 2, 3],
        cached: None,
    };
});

oracle_negative_case!(oracle_rejects_public_duplicate_attribute_key, |snapshot| {
    let attributes = oracle_public_attributes(snapshot);
    attributes[1] = attributes[0].clone();
});

oracle_negative_case!(
    oracle_rejects_public_attribute_cardinality_change,
    |snapshot| {
        oracle_public_attributes(snapshot).pop();
    }
);

oracle_negative_case!(
    oracle_rejects_public_wrong_typed_attribute_value,
    |snapshot| {
        oracle_public_attributes(snapshot)[0].value =
            PublicAttributeValue::String(StringAttributeValue {
                value: "not the recorded typed value".into(),
            });
    }
);

oracle_negative_case!(
    oracle_rejects_public_opening_duplicate_attribute_key,
    |snapshot| {
        let PublicOplogEntry::Start(call) = &mut snapshot.public[1].entry else {
            unreachable!()
        };
        let attributes = &mut call.span_started.as_mut().unwrap().attributes;
        attributes[1] = attributes[0].clone();
    }
);

oracle_negative_case!(
    oracle_rejects_public_update_wrong_typed_attribute_value,
    |snapshot| {
        let PublicOplogEntry::End(call) = &mut snapshot.public[2].entry else {
            unreachable!()
        };
        call.span_attributes.as_mut().unwrap().attributes[0].value =
            PublicAttributeValue::String(StringAttributeValue {
                value: "changed".into(),
            });
    }
);

oracle_negative_case!(oracle_rejects_public_span_nonmap_fact_change, |snapshot| {
    let PublicOplogEntry::Start(call) = &mut snapshot.public[1].entry else {
        unreachable!()
    };
    call.span_started
        .as_mut()
        .unwrap()
        .trace_states
        .push("unrecorded".into());
});

oracle_negative_case!(oracle_rejects_ordered_guest_input_change, |snapshot| {
    let PublicOplogEntry::AgentInvocationStarted(call) = &mut snapshot.public[0].entry else {
        unreachable!()
    };
    let PublicAgentInvocation::AgentInitialization(call) = &mut call.invocation else {
        unreachable!()
    };
    call.constructor_parameters = data_value!("second", "first");
});

oracle_negative_case!(oracle_rejects_span_stack_reordering, |snapshot| {
    let PublicOplogEntry::AgentInvocationStarted(call) = &mut snapshot.public[0].entry else {
        unreachable!()
    };
    let PublicAgentInvocation::AgentInitialization(call) = &mut call.invocation else {
        unreachable!()
    };
    call.invocation_context[0].swap(0, 1);
});

oracle_negative_case!(oracle_rejects_public_index_discontinuity, |snapshot| {
    snapshot.public[2].oplog_index = OplogIndex::from_u64(99);
});

oracle_negative_case!(oracle_rejects_public_attribution_change, |snapshot| {
    snapshot.public[0].attribution =
        PublicOplogEntryAttribution::Entity(PublicEntityInvocationContext {
            invocation: PublicEntityInvocation {
                entity: PublicAgentEntity {
                    kind: PublicAgentEntityKind::Tool,
                    name: "wrong entity".into(),
                },
                start_index: record_index(0),
                call_mode: PublicEntityCallMode::Synchronous,
                operation: None,
                env_overlay: None,
            },
            ancestors: Vec::new(),
        });
});

#[test]
fn oracle_rejects_late_settlement_record() {
    let expected = oracle_fixture();
    assert_prefix(&expected, &expected).unwrap();
    let mut actual = expected.clone();
    actual.raw.push(OplogEntry::CompletionDelivered {
        timestamp: Timestamp::from(1234_u64),
        start_index: record_index(1),
    });
    assert!(assert_snapshots_equal(&expected, &actual).is_err());
}

#[test]
fn oracle_rejects_payload_checksum_change() {
    let mut expected = oracle_fixture();
    let OplogEntry::AgentInvocationStarted { payload, .. } = &mut expected.raw[0] else {
        unreachable!()
    };
    *payload = OplogPayload::External {
        payload_id: PayloadId(uuid::Uuid::from_u128(1)),
        md5_hash: vec![0; 16],
        cached: None,
    };
    assert_prefix(&expected, &expected).unwrap();
    let mut actual = expected.clone();
    let OplogEntry::AgentInvocationStarted {
        payload: OplogPayload::External { md5_hash, .. },
        ..
    } = &mut actual.raw[0]
    else {
        unreachable!()
    };
    md5_hash[0] = 1;
    assert!(assert_prefix(&expected, &actual).is_err());
}
