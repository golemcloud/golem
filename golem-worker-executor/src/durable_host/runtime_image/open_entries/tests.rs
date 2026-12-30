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

use super::check;
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, FinishedResult, OplogEntry, OplogIndex, OplogPayload,
};
use golem_common::model::{
    AgentInvocationResult, InvocationRequestOperation, StoredAgentInvocationPayload, Timestamp,
};
use test_r::test;

fn index(index: u64) -> OplogIndex {
    OplogIndex::from_u64(index)
}

fn invocation() -> OplogEntry {
    invocation_with_id(1)
}

pub(in crate::durable_host::runtime_image) fn invocation_with_id(id: u128) -> OplogEntry {
    OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: uuid::Uuid::from_u128(id).into(),
        operation: Box::new(InvocationRequestOperation::SaveSnapshot),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
            caller: golem_common::model::caller::Caller::anonymous(),
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [3; 32],
                generation: 0,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    }
}

/// The result of the invocation `id`, whose background work can follow it with `awaits_settlement`.
fn result(id: u128, awaits_settlement: bool) -> OplogEntry {
    OplogEntry::AgentInvocationFinished {
        timestamp: Timestamp::now_utc(),
        invocation_id: uuid::Uuid::from_u128(id).into(),
        result: FinishedResult::Payload(OplogPayload::Inline(Box::new(
            AgentInvocationResult::AgentInitialization,
        ))),
        method_name: None,
        consumed_fuel: 0,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement,
    }
}

fn start(anchor: u64, parent: Option<u64>) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: parent.map(index),
        function_name: HostFunctionName::Custom("call".to_string()),
        invocation_id: Some(DurableInvocationId::new(index(anchor), 1)),
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::ReadRemote,
        span_started: None,
        denial: None,
    }
}

fn end(start: u64) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: index(start),
        response: None,
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    }
}

/// Checks a record that lists the invocations at `invocations` and every other entry as a call.
fn check_entries(
    invocations: &[u64],
    entries: impl IntoIterator<Item = (u64, OplogEntry)>,
) -> Result<(), String> {
    let entries = entries
        .into_iter()
        .map(|(at, entry)| (index(at), entry))
        .collect::<std::collections::BTreeMap<_, _>>();
    let invocations = invocations.iter().copied().map(index).collect::<Vec<_>>();
    let calls = entries
        .keys()
        .copied()
        .filter(|at| !invocations.contains(at))
        .collect();
    check(&RuntimeImageOpenEntries { invocations, calls }, &entries)
}

#[test]
fn calls_of_open_invocations_and_their_children_are_open() {
    assert_eq!(
        check_entries(
            &[2, 5],
            [
                (2, invocation()),
                (3, start(2, None)),
                (4, start(2, Some(3))),
                (5, invocation()),
                (6, start(5, None)),
                (7, end(6)),
                (8, end(4)),
            ]
        ),
        Ok(())
    );
}

#[test]
fn a_call_of_an_invocation_that_is_not_open_is_refused() {
    for entries in [
        // The invocation at 2 is not in the record.
        vec![(3, start(2, None)), (5, invocation())],
        // The parent call at 3 is not in the record, although its invocation is.
        vec![(5, invocation()), (6, start(5, Some(3)))],
    ] {
        let error = check_entries(&[5], entries).unwrap_err();
        assert!(
            error.contains("belongs to no open invocation or call"),
            "{error}"
        );
    }
}

/// The `Start` of the read of a result stream that the call at `parent` gave.
fn stream_read(anchor: u64, parent: u64) -> OplogEntry {
    let mut entry = start(anchor, Some(parent));
    let OplogEntry::Start { function_name, .. } = &mut entry else {
        unreachable!()
    };
    *function_name = HostFunctionName::RdbmsPostgresDbResultStreamGetNext;
    entry
}

#[test]
fn a_read_of_a_result_stream_belongs_to_its_invocation_and_not_to_the_call_that_gave_the_stream() {
    assert_eq!(
        check_entries(
            &[5],
            [(5, invocation()), (6, stream_read(5, 3)), (7, end(6))]
        ),
        Ok(())
    );
    // The invocation at 2 is not in the record.
    let error = check_entries(&[5], [(5, invocation()), (6, stream_read(2, 3))]).unwrap_err();
    assert!(
        error.contains("belongs to no open invocation or call"),
        "{error}"
    );
}

#[test]
fn a_result_needs_its_open_call_and_a_call_has_one_result() {
    let error = check_entries(&[2], [(2, invocation()), (4, end(3))]).unwrap_err();
    assert!(error.contains("ends a call that is not open"), "{error}");

    let error = check_entries(
        &[2],
        [
            (2, invocation()),
            (3, start(2, None)),
            (4, end(3)),
            (5, end(3)),
        ],
    )
    .unwrap_err();
    assert!(error.contains("both end the call 3"), "{error}");
}

#[test]
fn a_result_belongs_to_one_open_invocation_whose_background_work_goes_on() {
    let accepted = check_entries(
        &[2, 3, 4, 6],
        [
            (2, invocation_with_id(1)),
            (3, invocation_with_id(2)),
            (4, result(1, true)),
            (5, start(2, None)),
            (6, invocation_with_id(3)),
        ],
    );
    assert_eq!(accepted, Ok(()));
    for (invocations, entries) in [
        // No open invocation has the result.
        (
            vec![2, 4],
            vec![(2, invocation_with_id(1)), (4, result(2, true))],
        ),
        // The invocation ended with its result.
        (
            vec![2, 4],
            vec![(2, invocation_with_id(1)), (4, result(1, false))],
        ),
        // It has two results.
        (
            vec![2, 4, 5],
            vec![
                (2, invocation_with_id(1)),
                (4, result(1, true)),
                (5, result(1, true)),
            ],
        ),
    ] {
        let error = check_entries(&invocations, entries).unwrap_err();
        assert!(
            error.contains("neither the start nor the result of an open invocation"),
            "{error}"
        );
    }
}

#[test]
fn a_call_belongs_to_the_start_of_an_invocation_and_not_to_its_result() {
    let entries = |anchor| {
        [
            (2, invocation_with_id(1)),
            (4, result(1, true)),
            (5, start(anchor, None)),
        ]
    };
    assert_eq!(check_entries(&[2, 4], entries(2)), Ok(()));
    let error = check_entries(&[2, 4], entries(4)).unwrap_err();
    assert!(
        error.contains("the open call 5 belongs to no open invocation or call"),
        "{error}"
    );
}

#[test]
fn entries_of_the_wrong_kind_are_refused() {
    let error = check_entries(&[2], [(2, start(2, None))]).unwrap_err();
    assert!(
        error.contains("neither the start nor the result of an open invocation"),
        "{error}"
    );

    let error = check_entries(&[2], [(2, invocation()), (3, invocation())]).unwrap_err();
    assert!(error.contains("belongs to no durable call"), "{error}");
}
