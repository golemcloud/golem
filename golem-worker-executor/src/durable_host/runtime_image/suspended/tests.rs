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
use crate::durable_host::TcpSocketStreamDirection;
use crate::durable_host::concurrent::{
    Cancellable, DropEventQueue, LeaveIncompleteOnDrop, LeftIncomplete, live_unfinished_handle,
};
use crate::durable_host::runtime_image::codec::{
    GuestTaskImage, GuestTasks, InvocationImage, InvocationReturn, StoreImage, StreamOutputImage,
    TcpStreamImage,
};
use crate::durable_host::runtime_image::open_entries::tests::invocation_with_id;
use golem_common::model::durable_stream::SessionStreamRole;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, HostRequest, HostRequestNoInput, OplogEntry,
    OplogIndex, OplogPayload,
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

/// The error for the history `entries`, in which the guest waits for the timer 0, or `None` when
/// an image can hold it. The guest holds the calls at `held`.
fn postponed(entries: impl IntoIterator<Item = (u64, OplogEntry)>, held: &[u64]) -> Option<String> {
    postponed_with(entries, held, &LeftIncomplete::default())
}

/// As [`postponed`]. The guest dropped the calls at `left`, which stay without a terminal.
fn postponed_with(
    entries: impl IntoIterator<Item = (u64, OplogEntry)>,
    held: &[u64],
    left: &LeftIncomplete,
) -> Option<String> {
    let entries = entries
        .into_iter()
        .map(|(at, entry)| (index(at), entry))
        .collect::<BTreeMap<_, _>>();
    let is_held = |start: OplogIndex| held.contains(&u64::from(start));
    match CallTrees::find(&entries, &[id(0)], &[], is_held, |start| {
        left.contains(start)
    }) {
        Ok(trees) => {
            assert_eq!(
                trees.entries, trees.roots,
                "only the timer is in the record"
            );
            None
        }
        Err(postponed) => Some(postponed.reason),
    }
}

/// The `Start` of a custom durable invocation that the guest began as its call `ordinal`.
fn scope(ordinal: u64) -> OplogEntry {
    let mut entry = call(custom(), ordinal);
    let OplogEntry::Start { request, .. } = &mut entry else {
        unreachable!()
    };
    *request = Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
        HostRequestNoInput {},
    ))));
    entry
}

fn child(owner: u64) -> OplogEntry {
    start(
        HostFunctionName::WebsocketClientReceive,
        None,
        None,
        Some(owner),
    )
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
    CallTrees::find(&entries, ids, feeding, |_| false, |_| false)
        .map_err(|postponed| postponed.reason)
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

/// The read of the result stream that the call at `query` gave, as the guest's call `ordinal`.
fn stream_read(ordinal: u64, query: u64) -> OplogEntry {
    start(
        HostFunctionName::RdbmsPostgresDbResultStreamGetNext,
        Some(id(ordinal)),
        Some(query),
        None,
    )
}

#[test]
fn a_read_of_a_result_stream_is_a_call_of_the_guest() {
    let query = || call(HostFunctionName::RdbmsPostgresDbConnectionQueryStream, 0);
    let only_read = CallTrees {
        roots: vec![index(5)],
        entries: vec![index(5)],
    };
    assert_eq!(
        find(
            [(3, query()), (4, end(3)), (5, stream_read(1, 3))],
            &[id(1)]
        )
        .unwrap(),
        only_read
    );
    // An earlier invocation got the stream.
    assert_eq!(find([(5, stream_read(1, 1))], &[id(1)]).unwrap(), only_read);

    let error = find([(3, query()), (5, stream_read(1, 3))], &[id(1)]).unwrap_err();
    assert!(error.contains("at 3 is in flight"), "{error}");
    let error = find([(5, stream_read(1, 1)), (6, timer(2))], &[id(2)]).unwrap_err();
    assert!(error.contains("at 5 is in flight"), "{error}");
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

#[test]
fn a_dropped_custom_invocation_and_its_calls_are_not_in_flight() {
    let history = [(3, scope(1)), (4, child(3)), (5, child(4)), (6, timer(0))];
    assert_eq!(postponed(history.clone(), &[]), None);

    let error = postponed(history.clone(), &[3]).unwrap();
    assert!(error.contains("at 3 is in flight"), "{error}");
    let error = postponed(history, &[4]).unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
}

/// The calls that `queue` has yet to cancel, as [`postponed`] takes them.
fn queued_calls(queue: &mut DropEventQueue) -> Vec<u64> {
    queue.dropped_calls().into_iter().map(u64::from).collect()
}

#[test]
fn a_call_of_a_dropped_custom_invocation_is_in_flight_until_its_cancellation_is_taken() {
    let history = [(3, scope(1)), (4, child(3)), (5, timer(0))];
    let mut queue = DropEventQueue::new();
    drop(live_unfinished_handle::<Cancellable>(
        index(4),
        queue.sender(),
    ));
    let error = postponed(history.clone(), &queued_calls(&mut queue)).unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
    let error = postponed(history.clone(), &queued_calls(&mut queue)).unwrap();
    assert!(
        error.contains("at 4 is in flight"),
        "the look at the queue left the cancellation there: {error}"
    );

    assert_eq!(queue.take_all().len(), 1);
    let cancelled = OplogEntry::Cancelled {
        timestamp: Timestamp::now_utc(),
        start_index: index(4),
        partial: None,
        span_finished: None,
        awaited_rpc_binding: None,
    };
    assert_eq!(
        postponed(
            history.into_iter().chain([(6, cancelled)]),
            &queued_calls(&mut queue)
        ),
        None
    );
}

#[test]
fn a_call_of_a_dropped_custom_invocation_that_stays_incomplete_is_not_in_flight() {
    let mut queue = DropEventQueue::new();
    drop(live_unfinished_handle::<LeaveIncompleteOnDrop>(
        index(4),
        queue.sender(),
    ));
    let history = [(3, scope(1)), (4, child(3)), (5, timer(0))];
    assert_eq!(postponed(history, &queued_calls(&mut queue)), None);
}

#[test]
fn a_call_that_a_crash_left_in_an_ended_custom_invocation_is_not_in_flight() {
    let history = [
        (3, scope(1)),
        (4, child(3)),
        (5, child(3)),
        (6, end(5)),
        (7, end(3)),
        (8, timer(0)),
    ];
    assert_eq!(postponed(history, &[]), None);
}

#[test]
fn a_nested_custom_invocation_that_the_guest_holds_is_in_flight_after_its_parent_is_dropped() {
    let mut nested = scope(2);
    let OplogEntry::Start {
        parent_start_index, ..
    } = &mut nested
    else {
        unreachable!()
    };
    *parent_start_index = Some(index(3));
    let error = postponed([(3, scope(1)), (4, nested), (5, timer(0))], &[4]).unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
}

fn receive(ordinal: u64) -> OplogEntry {
    call(HostFunctionName::WebsocketClientReceive, ordinal)
}

#[test]
fn a_dropped_receive_is_in_flight_until_its_drop_is_known() {
    let history = [(3, receive(1)), (4, timer(0))];
    let mut queue = DropEventQueue::new();
    let session = live_unfinished_handle::<LeaveIncompleteOnDrop>(index(3), queue.sender());
    let error = postponed_with(history.clone(), &[], queue.left_incomplete()).unwrap();
    assert!(error.contains("at 3 is in flight"), "{error}");

    drop(session);
    assert!(queue.is_empty(), "the drop leaves no work");
    assert!(queue.take_all().is_empty());
    let left = queue.left_incomplete().clone();
    assert_eq!(postponed_with(history, &[], &left), None);
    // The drop of one receive says nothing of another one.
    let error = postponed_with(
        [(3, receive(1)), (4, receive(2)), (5, timer(0))],
        &[],
        &left,
    )
    .unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");

    queue.forget_left_incomplete(Some(index(3)));
    assert!(
        queue.left_incomplete().contains(index(3)),
        "its invocation is open"
    );
    queue.forget_left_incomplete(Some(index(4)));
    assert!(!queue.left_incomplete().contains(index(3)));
}

#[test]
fn a_start_from_an_image_knows_the_receives_that_were_dropped_before_it() {
    // The image at 6 names the receive at 4, for which the guest waits, and not the one at 3.
    let mut queue = DropEventQueue::new();
    queue.started_from(index(6), vec![index(4)]);
    let left = queue.left_incomplete();
    let history = |receive_at| [(receive_at, receive(1)), (8, timer(0))];
    assert_eq!(postponed_with(history(3), &[], left), None);
    let error = postponed_with(history(4), &[], left).unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
    let error = postponed_with(history(7), &[], left).unwrap();
    assert!(error.contains("at 7 is in flight"), "{error}");
}

/// What the agent knows after the guest dropped the call at `start`.
fn dropped(start: u64) -> LeftIncomplete {
    let mut queue = DropEventQueue::new();
    drop(live_unfinished_handle::<LeaveIncompleteOnDrop>(
        index(start),
        queue.sender(),
    ));
    queue.left_incomplete().clone()
}

#[test]
fn a_dropped_call_that_can_have_host_work_is_in_flight() {
    let connect = call(HostFunctionName::WebsocketClientConnect, 1);
    let error = postponed_with([(3, connect), (4, timer(0))], &[], &dropped(3)).unwrap();
    assert!(error.contains("at 3 is in flight"), "{error}");

    // A call that a dropped receive would have made does not end with it.
    let child = start(custom(), None, Some(3), None);
    let error = postponed_with(
        [(3, receive(1)), (4, child), (5, timer(0))],
        &[],
        &dropped(3),
    )
    .unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
}

#[test]
fn a_call_outside_a_dropped_custom_invocation_is_in_flight() {
    let error = postponed([(3, scope(1)), (4, timer(2)), (5, timer(0))], &[]).unwrap();
    assert!(error.contains("at 4 is in flight"), "{error}");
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
        tcp_streams: vec![],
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

#[test]
fn a_tcp_stream_of_an_image_is_the_recorded_call() {
    let image = |direction, ordinal| StoreImage {
        outputs: vec![],
        tcp_streams: vec![TcpStreamImage {
            invocation: index(ANCHOR),
            start: index(4),
            id: id(ordinal),
            direction,
            buffered: vec![],
        }],
        ..image_of_writer(InvocationReturn::Running, false, ANCHOR)
    };
    let entries = BTreeMap::from([
        (index(ANCHOR), invocation_with_id(1)),
        (
            index(4),
            call(HostFunctionName::P3SocketsTypesTcpSocketReceive, 1),
        ),
    ]);
    check_entries(&image(TcpSocketStreamDirection::Receive, 1), &entries).unwrap();
    for other in [
        image(TcpSocketStreamDirection::Send, 1),
        image(TcpSocketStreamDirection::Receive, 2),
    ] {
        let error = check_entries(&other, &entries).unwrap_err();
        assert!(error.contains("is not the recorded one"), "{error}");
    }
}
