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

use super::CallTrees;
use golem_common::model::Timestamp;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, DurableInvocationId, OplogEntry, OplogIndex,
};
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
    let entries = entries
        .into_iter()
        .map(|(at, entry)| (index(at), entry))
        .collect::<BTreeMap<_, _>>();
    CallTrees::find(&entries, ids).map_err(|postponed| postponed.reason)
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

#[test]
fn a_call_needs_exactly_one_start() {
    let error = find([(3, timer(0))], &[id(0), id(1)]).unwrap_err();
    assert!(error.contains("has no Start"), "{error}");

    let error = find([(3, timer(0)), (4, timer(0))], &[id(0)]).unwrap_err();
    assert!(error.contains("start the same call"), "{error}");
}
