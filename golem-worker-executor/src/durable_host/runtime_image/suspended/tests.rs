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

use super::{CallTrees, FeedingCall, check_entries};
use crate::durable_host::runtime_image::codec::{
    GuestTaskImage, GuestTasks, InvocationImage, InvocationReturn, StoreImage, StreamOutputImage,
};
use crate::durable_host::runtime_image::open_entries::tests::invocation_with_id;
use golem_common::model::durable_stream::SessionStreamRole;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, OplogEntry, OplogIndex,
};
use golem_common::model::{InvocationId, Timestamp};
use std::collections::BTreeMap;
use test_r::test;

const ANCHOR: u64 = 2;

fn index(index: u64) -> OplogIndex {
    OplogIndex::from_u64(index)
}

fn id(ordinal: u64) -> DurableInvocationId {
    DurableInvocationId::new(index(ANCHOR), ordinal)
}

/// The `Start` of the guest's import call `ordinal`.
fn call(function_name: HostFunctionName, ordinal: u64) -> OplogEntry {
    start(function_name, Some(id(ordinal)), None, None)
}

fn timer(ordinal: u64) -> OplogEntry {
    call(HostFunctionName::P3MonotonicClockWaitFor, ordinal)
}

fn start(
    function_name: HostFunctionName,
    invocation_id: Option<DurableInvocationId>,
    parent: Option<u64>,
    observational_owner: Option<u64>,
) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: parent.map(index),
        function_name,
        invocation_id,
        observational_owner: observational_owner.map(index),
        request: None,
        durable_function_type: DurableFunctionType::ReadLocal,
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

fn find(
    entries: impl IntoIterator<Item = (u64, OplogEntry)>,
    ids: &[DurableInvocationId],
) -> Result<CallTrees, String> {
    find_feeding(entries, ids, &[])
}

fn find_feeding(
    entries: impl IntoIterator<Item = (u64, OplogEntry)>,
    ids: &[DurableInvocationId],
    feeding: &[FeedingCall],
) -> Result<CallTrees, String> {
    let entries = entries
        .into_iter()
        .map(|(at, entry)| (index(at), entry))
        .collect::<BTreeMap<_, _>>();
    CallTrees::find(&entries, ids, feeding).map_err(|postponed| postponed.reason)
}

fn custom() -> HostFunctionName {
    HostFunctionName::Custom("other".to_string())
}

#[test]
fn a_tree_holds_the_call_its_children_and_their_results_in_the_order_of_the_ids() {
    let trees = find(
        [
            (3, timer(0)),
            (4, call(custom(), 1)),
            (5, start(custom(), None, Some(3), None)),
            (6, timer(2)),
            (7, end(4)),
            (8, end(5)),
            (9, end(3)),
        ],
        // The guest tasks list the later call first.
        &[id(2), id(0)],
    )
    .unwrap();
    assert_eq!(
        trees,
        CallTrees {
            roots: vec![index(6), index(3)],
            // The completed call at 4 and its result at 7 stay out.
            entries: [3, 5, 6, 8, 9].map(index).to_vec(),
        }
    );
}

#[test]
fn an_open_call_that_no_guest_task_waits_for_is_refused() {
    let error = find([(3, timer(0)), (4, timer(1))], &[id(0)]).unwrap_err();
    assert!(error.contains("at 4 is in flight"), "{error}");

    let error = find(
        [
            (3, timer(0)),
            (4, start(custom(), None, None, Some(3))),
            (5, end(4)),
        ],
        &[id(0)],
    )
    .unwrap_err();
    assert!(error.contains("belongs to a call of the guest"), "{error}");
}

#[test]
fn a_call_that_cannot_run_again_is_refused_although_its_result_is_recorded() {
    let error = find([(3, call(custom(), 0)), (4, end(3))], &[id(0)]).unwrap_err();
    assert!(error.contains("is in flight"), "{error}");
}

fn body() -> OplogEntry {
    call(HostFunctionName::P3HttpClientConsumeBody, 0)
}

fn chunk(parent: u64) -> OplogEntry {
    start(
        HostFunctionName::P3HttpClientConsumeBodyChunk,
        Some(id(0)),
        Some(parent),
        None,
    )
}

#[test]
fn a_body_keeps_only_its_start_and_the_chunk_that_the_guest_has_not_received() {
    let trees = find_feeding(
        [
            (3, body()),
            (4, chunk(3)),
            (5, end(4)),
            (6, timer(1)),
            (7, chunk(3)),
            (8, end(7)),
        ],
        &[id(1)],
        &[FeedingCall {
            start: index(3),
            undelivered: Some(index(7)),
        }],
    )
    .unwrap();
    assert_eq!(
        trees,
        CallTrees {
            // The body is no call that a guest task waits for.
            roots: vec![index(6)],
            entries: [3, 6, 7, 8].map(index).to_vec(),
        }
    );
}

#[test]
fn a_finished_body_whose_trailers_are_unread_keeps_its_result() {
    let trees = find_feeding(
        [(3, body()), (4, chunk(3)), (5, end(4)), (6, end(3))],
        &[],
        &[FeedingCall {
            start: index(3),
            undelivered: None,
        }],
    )
    .unwrap();
    assert_eq!(trees.entries, [3, 6].map(index).to_vec());
}

#[test]
fn a_body_with_an_open_chunk_that_its_task_does_not_name_is_refused() {
    let error = find_feeding(
        [(3, body()), (4, chunk(3))],
        &[],
        &[FeedingCall {
            start: index(3),
            undelivered: None,
        }],
    )
    .unwrap_err();
    assert!(error.contains("at 4 is in flight"), "{error}");
}

#[test]
fn a_body_that_started_before_the_replayed_entries_is_refused() {
    let error = find_feeding(
        [(6, timer(1))],
        &[id(1)],
        &[FeedingCall {
            start: index(3),
            undelivered: None,
        }],
    )
    .unwrap_err();
    assert!(
        error.contains("at 3 that feeds the guest is not in the replayed entries"),
        "{error}"
    );
}

#[test]
fn a_call_needs_exactly_one_start() {
    let error = find([(3, timer(0))], &[id(0), id(1)]).unwrap_err();
    assert!(error.contains("has no Start"), "{error}");

    let error = find([(3, timer(0)), (4, timer(0))], &[id(0)]).unwrap_err();
    assert!(error.contains("start the same call"), "{error}");
}

/// An image of the invocation at 2, whose export returned as `returned`, and which writes the
/// stream of the invocation at `writer`. Its guest task returned if `task_returned`.
fn image_of_writer(returned: InvocationReturn, task_returned: bool, writer: u64) -> StoreImage {
    StoreImage {
        memories: vec![],
        globals: vec![],
        tables: vec![],
        dropped_segments: vec![],
        gc_heap: None,
        handles: vec![],
        host_resources: vec![],
        guest_tasks: GuestTasks {
            tasks: vec![GuestTaskImage {
                instance: 0,
                export: 0,
                context_slots: vec![],
                thread: 1,
                set: 1,
                returned: task_returned,
                retry_scopes: vec![],
            }],
            ..Default::default()
        },
        invocations: vec![InvocationImage {
            start: index(ANCHOR),
            returned,
            import_ordinals: vec![],
            retry_point: index(ANCHOR),
            scope_card_mint_ordinal: 0,
            tool_attempt_ordinals: vec![],
            trap_retry_scopes: vec![],
            spans: vec![],
            current_span_id: SpanId::generate(),
            cancel_delivered: false,
        }],
        bodies: vec![],
        transmissions: vec![],
        inputs: vec![],
        outputs: vec![StreamOutputImage {
            invocation: index(writer),
            role: SessionStreamRole::Output,
            transport_stream_id: 0,
            accepted: 0,
            last: None,
            ended: false,
            outcome_given: false,
        }],
    }
}

fn streaming(invocation: u128) -> InvocationReturn {
    InvocationReturn::Streaming {
        invocation: InvocationId(uuid::Uuid::from_u128(invocation)),
        consumed_fuel: 0,
    }
}

#[test]
fn a_returned_invocation_that_writes_streams_has_no_result_in_the_open_entries() {
    let entries = BTreeMap::from([(index(ANCHOR), invocation_with_id(1))]);
    check_entries(&image_of_writer(streaming(1), true, ANCHOR), &entries).unwrap();

    for (image, reason) in [
        (
            image_of_writer(streaming(1), false, ANCHOR),
            "do not agree on their return",
        ),
        (
            image_of_writer(streaming(2), true, ANCHOR),
            "is not the one whose result has streams",
        ),
        (
            image_of_writer(streaming(1), true, ANCHOR + 1),
            "in the result of no returned invocation",
        ),
        (
            image_of_writer(InvocationReturn::Running, false, ANCHOR),
            "in the result of no returned invocation",
        ),
        (
            image_of_writer(InvocationReturn::Recorded(index(3)), true, ANCHOR),
            "names other invocations",
        ),
    ] {
        let error = check_entries(&image, &entries).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}
