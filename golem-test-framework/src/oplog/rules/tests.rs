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

use super::{Boundary, Calls, Count, Forbid, Key, OplogRules, Terminals, Until};
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationFinishedParams, AgentInvocationStartedParams, CancelledParams, EndParams,
    SaveSnapshotParameters, StartParams,
};
use golem_common::model::oplog::{
    DurableFunctionType, OplogIndex, ProcessOplogEntriesParameters, PublicAgentInvocation,
    PublicAgentInvocationResult, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex,
};
use golem_common::model::{InvocationId, Timestamp};
use golem_schema::Empty;
use test_r::test;

fn started() -> PublicOplogEntry {
    PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: InvocationId::new(),
        invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
            caller: PublicCaller::new(&Caller::anonymous(), ClaimVisibility::Hidden),
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0; 32],
                generation: 0,
            },
            scope_card_id: None,
        },
    })
}

fn finished() -> PublicOplogEntry {
    PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
        timestamp: Timestamp::now_utc(),
        invocation_id: InvocationId::new(),
        result: PublicAgentInvocationResult::ManualUpdate(Empty {}),
        method_name: None,
        consumed_fuel: 0,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: false,
    })
}

fn start(name: &str) -> PublicOplogEntry {
    PublicOplogEntry::Start(StartParams {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: name.into(),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteLocal.into(),
        span_started: None,
        denial: None,
    })
}

fn end(start: u64) -> PublicOplogEntry {
    PublicOplogEntry::End(EndParams {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start),
        response: None,
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
    })
}

fn cancelled(start: u64) -> PublicOplogEntry {
    PublicOplogEntry::Cancelled(CancelledParams {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start),
        partial: None,
        span_finished: None,
    })
}

fn indexed(entries: Vec<PublicOplogEntry>) -> Vec<PublicOplogEntryWithIndex> {
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| PublicOplogEntryWithIndex {
            oplog_index: OplogIndex::from_u64(index as u64 + 1),
            attribution: PublicOplogEntryAttribution::agent(),
            entry,
        })
        .collect()
}

fn index(n: u64) -> OplogIndex {
    OplogIndex::from_u64(n)
}

#[test]
fn call_terminals_count_end_and_cancelled_unless_ends_only() {
    let oplog = indexed(vec![start("a"), end(1), cancelled(1), start("b")]);
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::named("a"))
            .each_has(Terminals::exactly(1))
            .ensure()
            .is_err()
    );
    OplogRules::of(&oplog)
        .calls(Calls::named("a"))
        .each_has(Terminals::exactly(1).ends_only())
        .calls(Calls::named("b"))
        .each_has(Terminals::none())
        .check();
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::named("a"))
            .each_has(Terminals::at_least(1).no_cancelled())
            .ensure()
            .is_err()
    );
}

#[test]
fn call_terminals_after_start_ignore_an_earlier_terminal() {
    let oplog = indexed(vec![end(2), start("a")]);
    OplogRules::of(&oplog)
        .calls(Calls::all())
        .each_has(Terminals::exactly(1))
        .check();
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::all())
            .each_has(Terminals::exactly(1).after_start())
            .ensure()
            .is_err()
    );
}

#[test]
fn call_selections_combine() {
    let oplog = indexed(vec![start("x::a"), start("y::a"), end(2), start("x::b")]);
    OplogRules::of(&oplog)
        .calls(Calls::name_ends_with("::a").and(Calls::after(index(1))))
        .each_has(Terminals::exactly(1))
        .calls(
            Calls::matching("x::*", |_, start| start.function_name.starts_with("x::"))
                .except(index(1))
                .or(Calls::before(index(1))),
        )
        .each_has(Terminals::none())
        .calls(Calls::named("x::a"))
        .each_before(index(2))
        .check();
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::all())
            .each_before(index(4))
            .ensure()
            .is_err()
    );
}

#[test]
fn nothing_after_the_last_finished_stops_at_the_next_invocation() {
    let oplog = indexed(vec![
        started(),
        finished(),
        cancelled(9),
        started(),
        start("a"),
    ]);
    OplogRules::of(&oplog)
        .nothing_after(
            Boundary::LastFinished,
            Until::NextInvocationStarted,
            Forbid::START_END,
        )
        .check();
    for (until, forbid) in [
        (Until::NextInvocationStarted, Forbid::START_END_CANCELLED),
        (Until::End, Forbid::START_END),
    ] {
        assert!(
            OplogRules::of(&oplog)
                .nothing_after(Boundary::LastFinished, until, forbid)
                .ensure()
                .is_err()
        );
    }
    assert!(
        OplogRules::of(&oplog[..1])
            .nothing_after(Boundary::LastFinished, Until::End, Forbid::START_END)
            .ensure()
            .is_err(),
        "a missing boundary fails the rule"
    );
}

#[test]
fn counts_compare_totals() {
    let oplog = indexed(vec![started(), finished(), started()]);
    OplogRules::of(&oplog)
        .invocation_starts(Count::exactly(2))
        .finished(Count::at_most(1))
        .failed(Count::exactly(0))
        .settled(Count::exactly(0))
        .count("Start", Count::exactly(0), |entry| {
            matches!(entry, PublicOplogEntry::Start(_))
        })
        .check();
    assert!(
        OplogRules::of(&oplog)
            .finished(Count::at_least(2))
            .ensure()
            .is_err()
    );
}

#[test]
fn an_invocation_key_counts_any_finished_in_its_segment() {
    let id = InvocationId::new();
    let mut oplog = indexed(vec![
        started(),
        finished(),
        finished(),
        started(),
        finished(),
    ]);
    let PublicOplogEntry::AgentInvocationStarted(params) = &mut oplog[0].entry else {
        unreachable!()
    };
    params.invocation = PublicAgentInvocation::ProcessOplogEntries(ProcessOplogEntriesParameters {
        invocation_id: id,
        caller: PublicCaller::new(&Caller::anonymous(), ClaimVisibility::Hidden),
    });
    OplogRules::of(&oplog)
        .invocation(Key::Any(id))
        .started(Count::exactly(1))
        .finished_in_segment(Count::exactly(2))
        .segments_finished(Count::exactly(1))
        .and()
        .check();
    assert!(
        OplogRules::of(&oplog)
            .invocation(Key::Method(id))
            .started(Count::exactly(1))
            .and()
            .ensure()
            .is_err(),
        "a method key does not select other invocation kinds"
    );
}

#[test]
fn serial_invocations_and_calls_inside_them() {
    let serial = indexed(vec![
        start("init"),
        end(1),
        started(),
        finished(),
        started(),
        finished(),
    ]);
    OplogRules::of(&serial)
        .serial_invocations()
        .calls_inside_invocations()
        .calls_closed_before_finished()
        .check();

    let overlapping = indexed(vec![started(), started(), finished()]);
    assert!(
        OplogRules::of(&overlapping)
            .serial_invocations()
            .ensure()
            .is_err()
    );
    let unfinished = indexed(vec![started(), finished(), started()]);
    assert!(
        OplogRules::of(&unfinished)
            .serial_invocations()
            .ensure()
            .is_err()
    );

    let between = indexed(vec![
        started(),
        finished(),
        start("a"),
        started(),
        finished(),
    ]);
    assert!(
        OplogRules::of(&between)
            .calls_inside_invocations()
            .ensure()
            .is_err()
    );
    let open = indexed(vec![started(), start("a"), finished(), end(2)]);
    assert!(
        OplogRules::of(&open)
            .calls_closed_before_finished()
            .ensure()
            .is_err()
    );
}

#[test]
fn settled_history_combines_with_other_rules() {
    let settled = indexed(vec![started(), start("a"), end(2), finished()]);
    OplogRules::of(&settled)
        .settled_history(|shape| shape.no_background_work())
        .finished(Count::exactly(1))
        .check();
    let open = indexed(vec![started(), start("a"), finished()]);
    assert!(
        OplogRules::of(&open)
            .settled_history(|shape| shape)
            .ensure()
            .is_err()
    );
    OplogRules::of(&open)
        .settled_history(|shape| shape.crashed_during(index(2)))
        .check();
}

#[test]
fn listed_calls_count_terminals_of_absent_starts() {
    let oplog = indexed(vec![start("a"), end(1), end(9), cancelled(9)]);
    OplogRules::of(&oplog)
        .calls(Calls::at(&[index(1)]))
        .each_has(Terminals::exactly(1))
        .calls(Calls::at(&[index(1), index(9)]))
        .count(Count::exactly(2))
        .calls(Calls::at(&[index(1), index(9)]))
        .total(Terminals::exactly(1).cancelled_only())
        .calls(Calls::at(&[index(9)]))
        .any_has(Terminals::exactly(2))
        .check();
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::at(&[index(9)]))
            .each_has(Terminals::exactly(1))
            .ensure()
            .is_err(),
        "a listed Start that is absent still has its terminals counted"
    );
}

#[test]
fn index_rules_compare_oplog_indexes_not_positions() {
    let mut oplog = indexed(vec![start("a"), end(1), start("b")]);
    oplog.swap(1, 2);
    OplogRules::of(&oplog)
        .no_entries_after_index(index(3), Forbid::START_END_CANCELLED)
        .calls(Calls::named("a"))
        .terminals_before(index(3))
        .calls(Calls::named("b"))
        .each_after(index(2))
        .check();
    assert!(
        OplogRules::of(&oplog)
            .no_entries_after_index(index(2), Forbid::START_END)
            .ensure()
            .is_err()
    );
    assert!(
        OplogRules::of(&oplog)
            .calls(Calls::all())
            .terminals_before(index(2))
            .ensure()
            .is_err()
    );
}

#[test]
fn per_id_finished_rules() {
    let first = InvocationId::new();
    let second = InvocationId::new();
    let finished_as = |id: InvocationId| {
        let mut entry = finished();
        let PublicOplogEntry::AgentInvocationFinished(params) = &mut entry else {
            unreachable!()
        };
        params.invocation_id = id;
        entry
    };
    let settled_as = |id: InvocationId| {
        PublicOplogEntry::AgentInvocationSettled(
            golem_common::model::oplog::public_oplog_entry::AgentInvocationSettledParams {
                timestamp: Timestamp::now_utc(),
                invocation_id: id,
                consumed_fuel: 0,
            },
        )
    };
    let oplog = indexed(vec![
        started(),
        finished_as(first),
        settled_as(first),
        started(),
        finished_as(second),
        finished_as(second),
        settled_as(second),
    ]);
    assert!(
        OplogRules::of(&oplog)
            .each_invocation_finished(Count::exactly(1))
            .ensure()
            .is_err()
    );
    OplogRules::of(&oplog[..3])
        .each_invocation_finished(Count::exactly(1))
        .finished_then_settled()
        .check();
    assert!(
        OplogRules::of(&oplog[..2])
            .finished_then_settled()
            .ensure()
            .is_err()
    );
    OplogRules::of(&oplog)
        .invocation(Key::Any(InvocationId::new()))
        .started(Count::exactly(0))
        .segments_finished(Count::exactly(0))
        .and()
        .check();
}

#[test]
fn calls_pair_up_allows_an_index_to_open_again_after_it_closed() {
    let oplog = indexed(vec![start("a"), end(1)]);
    let mut reused = oplog.clone();
    reused.extend(oplog.clone());
    OplogRules::of(&reused).calls_pair_up().check();
    let mut open_twice = oplog.clone();
    open_twice.insert(1, oplog[0].clone());
    assert!(
        OplogRules::of(&open_twice)
            .calls_pair_up()
            .ensure()
            .is_err()
    );
    assert!(
        OplogRules::of(&oplog[1..])
            .calls_pair_up()
            .ensure()
            .is_err()
    );
    assert!(
        OplogRules::of(&oplog[..1])
            .calls_pair_up()
            .ensure()
            .is_err()
    );
}

#[test]
fn indexed_counts_see_the_oplog_index() {
    let oplog = indexed(vec![started(), start("a"), started()]);
    OplogRules::of(&oplog)
        .count_indexed(
            "AgentInvocationStarted after 1",
            Count::exactly(1),
            |entry| {
                entry.oplog_index > index(1)
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            },
        )
        .check();
}

#[test]
fn finished_entries_name_the_invocation_that_started_last() {
    let id = InvocationId::new();
    let mut with_id = started();
    let PublicOplogEntry::AgentInvocationStarted(params) = &mut with_id else {
        unreachable!()
    };
    params.invocation = PublicAgentInvocation::ProcessOplogEntries(ProcessOplogEntriesParameters {
        invocation_id: id,
        caller: PublicCaller::new(&Caller::anonymous(), ClaimVisibility::Hidden),
    });
    let mut own_finished = finished();
    let PublicOplogEntry::AgentInvocationFinished(params) = &mut own_finished else {
        unreachable!()
    };
    params.invocation_id = id;
    let oplog = indexed(vec![
        finished(),
        with_id.clone(),
        own_finished.clone(),
        started(),
        finished(),
    ]);
    OplogRules::of(&oplog)
        .finished_names_preceding_started()
        .check();
    let wrong = indexed(vec![with_id, finished()]);
    assert!(
        OplogRules::of(&wrong)
            .finished_names_preceding_started()
            .ensure()
            .is_err()
    );
}
