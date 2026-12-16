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

//! Named rules over a public oplog or a slice of one, for the shape checks that look at part of
//! a history instead of the whole settled history that [`super::OplogShape`] checks.
//!
//! Nothing is checked by default: each method adds one rule, and [`OplogRules::check`] reports
//! every broken rule at once. Each rule states its own choices (which calls, which terminals,
//! which boundary, which entries), so a check that deliberately differs from the settled-history
//! rules says how at its call site.

use super::shape::OplogShape;
use super::view::{OplogView, started_invocation_id};
use golem_common::model::InvocationId;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentEntityKind, PublicAgentInvocation, PublicOplogEntry,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex,
};
use std::collections::HashSet;
use std::fmt;
use std::ops::BitOr;
use std::rc::Rc;

type StartPredicate = Rc<dyn Fn(&PublicOplogEntryWithIndex, &StartParams) -> bool>;
type EntryPredicate = Box<dyn Fn(&PublicOplogEntry) -> bool>;
type IndexedPredicate = Box<dyn Fn(&PublicOplogEntryWithIndex) -> bool>;

/// A set of rules over a public oplog or a slice of one.
pub struct OplogRules<'a> {
    oplog: &'a [PublicOplogEntryWithIndex],
    rules: Vec<Rule<'a>>,
}

enum Rule<'a> {
    SettledHistory(OplogShape<'a>),
    CallTerminals(Calls, Terminals),
    CallsBefore(Calls, OplogIndex),
    CallsAfter(Calls, OplogIndex),
    CallsCount(Calls, Count),
    CallsTotal(Calls, Terminals),
    CallsAny(Calls, Terminals),
    CallTerminalsBefore(Calls, OplogIndex),
    NoEntriesAfterIndex(OplogIndex, Forbid),
    CallsPairUp,
    CountIndexed(String, IndexedPredicate, Count),
    FinishedThenSettled,
    EachInvocationFinished(Count),
    FinishedNamesPrecedingStarted,
    NothingAfter(Boundary, Until, Forbid),
    Count(String, EntryPredicate, Count),
    Invocation(Key, InvocationCounts),
    SerialInvocations,
    CallsInsideInvocations,
    CallsClosedBeforeFinished,
}

impl<'a> OplogRules<'a> {
    pub fn of(oplog: &'a [PublicOplogEntryWithIndex]) -> Self {
        Self {
            oplog,
            rules: Vec::new(),
        }
    }

    /// The oplog is a settled history as [`OplogShape::assert_settled`] defines it, with the
    /// exceptions that `configure` names, for a check that adds rules to the settled-history
    /// rules.
    pub fn settled_history(self, configure: impl FnOnce(OplogShape<'a>) -> OplogShape<'a>) -> Self {
        let shape = configure(OplogShape::of(self.oplog));
        self.with(Rule::SettledHistory(shape))
    }

    /// Selects the `Start` entries that the next call rule applies to.
    pub fn calls(self, calls: Calls) -> CallRules<'a> {
        CallRules { rules: self, calls }
    }

    /// No entry that `forbid` names comes after `boundary`, up to `until`.
    pub fn nothing_after(self, boundary: Boundary, until: Until, forbid: Forbid) -> Self {
        self.with(Rule::NothingAfter(boundary, until, forbid))
    }

    /// The number of `AgentInvocationStarted` entries is `count`.
    pub fn invocation_starts(self, count: Count) -> Self {
        self.count("AgentInvocationStarted", count, |entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))
        })
    }

    /// The number of `AgentInvocationFinished` entries is `count`.
    pub fn finished(self, count: Count) -> Self {
        self.count("AgentInvocationFinished", count, |entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))
        })
    }

    /// The number of `AgentInvocationFailed` entries is `count`.
    pub fn failed(self, count: Count) -> Self {
        self.count("AgentInvocationFailed", count, |entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationFailed(_))
        })
    }

    /// The number of `AgentInvocationSettled` entries is `count`.
    pub fn settled(self, count: Count) -> Self {
        self.count("AgentInvocationSettled", count, |entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationSettled(_))
        })
    }

    /// The number of entries that `predicate` accepts is `count`; `what` names them in the
    /// failure. `count(what, Count::exactly(0), ..)` forbids them.
    pub fn count(
        self,
        what: impl Into<String>,
        count: Count,
        predicate: impl Fn(&PublicOplogEntry) -> bool + 'static,
    ) -> Self {
        self.with(Rule::Count(what.into(), Box::new(predicate), count))
    }

    /// Selects the invocations of `key` for the next invocation rule.
    pub fn invocation(self, key: Key) -> InvocationRules<'a> {
        InvocationRules {
            rules: self,
            key,
            counts: InvocationCounts::default(),
        }
    }

    /// No entry that `forbid` names has an oplog index greater than `index`. Unlike
    /// [`OplogRules::nothing_after`], this compares oplog indexes, not positions.
    pub fn no_entries_after_index(self, index: OplogIndex, forbid: Forbid) -> Self {
        self.with(Rule::NoEntriesAfterIndex(index, forbid))
    }

    /// The number of entries that `predicate` accepts is `count`. The predicate also sees the
    /// entry's oplog index, for a count inside an index window.
    pub fn count_indexed(
        self,
        what: impl Into<String>,
        count: Count,
        predicate: impl Fn(&PublicOplogEntryWithIndex) -> bool + 'static,
    ) -> Self {
        self.with(Rule::CountIndexed(what.into(), Box::new(predicate), count))
    }

    /// Calls pair up in oplog order: a `Start` opens its index and fails when that index is
    /// already open, an `End` or `Cancelled` closes an open index and fails when it is not open,
    /// and no index is open at the end. An index may open again after its call closed.
    pub fn calls_pair_up(self) -> Self {
        self.with(Rule::CallsPairUp)
    }

    /// Each `AgentInvocationFinished` has exactly one `AgentInvocationSettled` that names its
    /// invocation ID at a greater oplog index.
    pub fn finished_then_settled(self) -> Self {
        self.with(Rule::FinishedThenSettled)
    }

    /// For each invocation ID that an `AgentInvocationFinished` names, the number of
    /// `AgentInvocationFinished` entries that name it is `count`.
    pub fn each_invocation_finished(self, count: Count) -> Self {
        self.with(Rule::EachInvocationFinished(count))
    }

    /// Each `AgentInvocationFinished` after an `AgentInvocationStarted` with an invocation ID
    /// names that ID, and the number of such starts equals the number of such finishes. An
    /// `AgentInvocationStarted` without an ID (a snapshot or a manual update) ends the
    /// current invocation, and a `Finished` with no current invocation is not checked.
    pub fn finished_names_preceding_started(self) -> Self {
        self.with(Rule::FinishedNamesPrecedingStarted)
    }

    /// `AgentInvocationStarted` and `AgentInvocationFinished` alternate, starting with a
    /// `Started`, and the last invocation is finished. `AgentInvocationFailed` is not a
    /// terminal for this rule, and the entries' invocation IDs are not compared.
    pub fn serial_invocations(self) -> Self {
        self.with(Rule::SerialInvocations)
    }

    /// No `Start`, `End` or `Cancelled` comes between an `AgentInvocationFinished` and the next
    /// `AgentInvocationStarted`. Entries before the first `AgentInvocationStarted` are allowed.
    pub fn calls_inside_invocations(self) -> Self {
        self.with(Rule::CallsInsideInvocations)
    }

    /// No `Start` before an `AgentInvocationFinished` is still open at that `Finished`: each one
    /// has an `End` or `Cancelled` before it.
    pub fn calls_closed_before_finished(self) -> Self {
        self.with(Rule::CallsClosedBeforeFinished)
    }

    /// Panics with every broken rule and a rendering of the oplog.
    #[track_caller]
    pub fn check(self) {
        if let Err(error) = self.ensure() {
            panic!("{error}");
        }
    }

    /// Fails with every broken rule and a rendering of the oplog.
    pub fn ensure(self) -> anyhow::Result<()> {
        let violations = self.violations();
        anyhow::ensure!(
            violations.is_empty(),
            "the oplog breaks its shape rules:\n  - {}\noplog: {}",
            violations.join("\n  - "),
            self.oplog.describe()
        );
        Ok(())
    }

    fn with(mut self, rule: Rule<'a>) -> Self {
        self.rules.push(rule);
        self
    }

    fn violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        for rule in &self.rules {
            match rule {
                Rule::SettledHistory(shape) => violations.extend(shape.violations()),
                Rule::CallTerminals(calls, terminals) => {
                    self.check_call_terminals(calls, terminals, &mut violations)
                }
                Rule::CallsBefore(calls, index) => {
                    for (_, entry, params) in self.selected(calls) {
                        if entry.oplog_index >= *index {
                            violations.push(format!(
                                "Start({}) at {} of {calls} is not before {index}",
                                params.function_name, entry.oplog_index
                            ));
                        }
                    }
                }
                Rule::CallsAfter(calls, index) => {
                    for (_, entry, params) in self.selected(calls) {
                        if entry.oplog_index <= *index {
                            violations.push(format!(
                                "Start({}) at {} of {calls} is not after {index}",
                                params.function_name, entry.oplog_index
                            ));
                        }
                    }
                }
                Rule::CallsCount(calls, count) => {
                    let actual = self.call_records(calls).len();
                    if !count.accepts(actual) {
                        violations.push(format!("{actual} Starts of {calls}, expected {count}"));
                    }
                }
                Rule::CallsTotal(calls, terminals) => {
                    let total: usize = self
                        .call_records(calls)
                        .iter()
                        .map(|(start, position)| self.counted(*start, *position, terminals))
                        .sum();
                    if !terminals.count.accepts(total) {
                        violations.push(format!(
                            "the Starts of {calls} have {total} terminals in total, expected {}",
                            terminals.count
                        ));
                    }
                }
                Rule::CallsAny(calls, terminals) => {
                    if !self.call_records(calls).iter().any(|(start, position)| {
                        terminals
                            .count
                            .accepts(self.counted(*start, *position, terminals))
                    }) {
                        violations.push(format!(
                            "no Start of {calls} has {} terminals",
                            terminals.count
                        ));
                    }
                }
                Rule::CallTerminalsBefore(calls, index) => {
                    for (start, _) in self.call_records(calls) {
                        let call = self.oplog.call(start);
                        for terminal in call.ends.iter().chain(call.cancellations.iter()) {
                            if terminal.oplog_index >= *index {
                                violations.push(format!(
                                    "the terminal at {} of the Start at {start} of {calls} is not \
                                     before {index}",
                                    terminal.oplog_index
                                ));
                            }
                        }
                    }
                }
                Rule::NoEntriesAfterIndex(index, forbid) => {
                    for entry in self.oplog {
                        if entry.oplog_index > *index && forbid.forbids(&entry.entry) {
                            violations.push(format!(
                                "{} at {} comes after {index}",
                                entry.entry.entry_type(),
                                entry.oplog_index
                            ));
                        }
                    }
                }
                Rule::CallsPairUp => self.check_calls_pair_up(&mut violations),
                Rule::CountIndexed(what, predicate, count) => {
                    let actual = self.oplog.iter().filter(|entry| predicate(entry)).count();
                    if !count.accepts(actual) {
                        violations.push(format!("{actual} {what} entries, expected {count}"));
                    }
                }
                Rule::FinishedThenSettled => self.check_finished_then_settled(&mut violations),
                Rule::EachInvocationFinished(count) => {
                    let mut finished: Vec<(&InvocationId, usize)> = Vec::new();
                    for entry in self.oplog {
                        if let PublicOplogEntry::AgentInvocationFinished(params) = &entry.entry {
                            match finished
                                .iter_mut()
                                .find(|(id, _)| **id == params.invocation_id)
                            {
                                Some((_, n)) => *n += 1,
                                None => finished.push((&params.invocation_id, 1)),
                            }
                        }
                    }
                    for (id, n) in finished {
                        if !count.accepts(n) {
                            violations.push(format!(
                                "invocation {id} is finished {n} times, expected {count}"
                            ));
                        }
                    }
                }
                Rule::FinishedNamesPrecedingStarted => {
                    self.check_finished_names_preceding_started(&mut violations)
                }
                Rule::NothingAfter(boundary, until, forbid) => {
                    self.check_nothing_after(boundary, *until, *forbid, &mut violations)
                }
                Rule::Count(what, predicate, count) => {
                    let actual = self.oplog.count_of(predicate);
                    if !count.accepts(actual) {
                        violations.push(format!("{actual} {what} entries, expected {count}"));
                    }
                }
                Rule::Invocation(key, counts) => {
                    self.check_invocation(key, counts, &mut violations)
                }
                Rule::SerialInvocations => self.check_serial(&mut violations),
                Rule::CallsInsideInvocations => self.check_calls_inside(&mut violations),
                Rule::CallsClosedBeforeFinished => {
                    self.check_closed_before_finished(&mut violations)
                }
            }
        }
        violations
    }

    fn selected<'b>(
        &'b self,
        calls: &'b Calls,
    ) -> impl Iterator<Item = (usize, &'a PublicOplogEntryWithIndex, &'a StartParams)> + 'b {
        self.oplog
            .iter()
            .enumerate()
            .filter_map(move |(position, entry)| match &entry.entry {
                PublicOplogEntry::Start(params) if (calls.predicate)(entry, params) => {
                    Some((position, entry, params))
                }
                _ => None,
            })
    }

    /// The selected calls as their `Start` index and the position of the `Start`, which is
    /// `None` for a listed index whose `Start` is not in the oplog.
    fn call_records(&self, calls: &Calls) -> Vec<(OplogIndex, Option<usize>)> {
        match &calls.listed {
            Some(listed) => listed
                .iter()
                .map(|start| {
                    let position = self.oplog.iter().position(|entry| {
                        entry.oplog_index == *start
                            && matches!(entry.entry, PublicOplogEntry::Start(_))
                    });
                    (*start, position)
                })
                .collect(),
            None => self
                .selected(calls)
                .map(|(position, entry, _)| (entry.oplog_index, Some(position)))
                .collect(),
        }
    }

    /// The terminals of the call at `start` that `terminals` counts.
    fn counted(&self, start: OplogIndex, position: Option<usize>, terminals: &Terminals) -> usize {
        let call = self.oplog.call(start);
        let counted = |found: &[&PublicOplogEntryWithIndex]| {
            found
                .iter()
                .filter(|terminal| {
                    !terminals.after_start
                        || position.is_none_or(|position| self.position(terminal) > position)
                })
                .count()
        };
        let ends = counted(&call.ends);
        let cancellations = counted(&call.cancellations);
        match (terminals.ends_only, terminals.cancelled_only) {
            (true, _) => ends,
            (_, true) => cancellations,
            _ => ends + cancellations,
        }
    }

    fn check_call_terminals(
        &self,
        calls: &Calls,
        terminals: &Terminals,
        violations: &mut Vec<String>,
    ) {
        for (start, position) in self.call_records(calls) {
            let actual = self.counted(start, position, terminals);
            if !terminals.count.accepts(actual) {
                violations.push(format!(
                    "the Start at {start} of {calls} has {actual} {}, expected {}",
                    if terminals.ends_only {
                        "End entries"
                    } else if terminals.cancelled_only {
                        "Cancelled entries"
                    } else {
                        "terminals"
                    },
                    terminals.count
                ));
            }
            if terminals.no_cancelled && !self.oplog.call(start).cancellations.is_empty() {
                violations.push(format!("the Start at {start} of {calls} is Cancelled"));
            }
        }
    }

    fn check_calls_pair_up(&self, violations: &mut Vec<String>) {
        let mut open = HashSet::new();
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::Start(_) => {
                    if !open.insert(entry.oplog_index) {
                        violations.push(format!(
                            "the Start at {} opens a call that is already open",
                            entry.oplog_index
                        ));
                    }
                }
                PublicOplogEntry::End(params) if !open.remove(&params.start_index) => violations
                    .push(format!(
                        "the End at {} closes no open call at {}",
                        entry.oplog_index, params.start_index
                    )),
                PublicOplogEntry::Cancelled(params) if !open.remove(&params.start_index) => {
                    violations.push(format!(
                        "the Cancelled at {} closes no open call at {}",
                        entry.oplog_index, params.start_index
                    ))
                }
                _ => {}
            }
        }
        if !open.is_empty() {
            let mut open: Vec<_> = open.into_iter().collect();
            open.sort();
            violations.push(format!("the calls at {open:?} are still open"));
        }
    }

    fn check_finished_then_settled(&self, violations: &mut Vec<String>) {
        for entry in self.oplog {
            let PublicOplogEntry::AgentInvocationFinished(finished) = &entry.entry else {
                continue;
            };
            let settled = self
                .oplog
                .iter()
                .filter(|candidate| {
                    candidate.oplog_index > entry.oplog_index
                        && matches!(&candidate.entry, PublicOplogEntry::AgentInvocationSettled(settled)
                            if settled.invocation_id == finished.invocation_id)
                })
                .count();
            if settled != 1 {
                violations.push(format!(
                    "the AgentInvocationFinished at {} has {settled} AgentInvocationSettled after it",
                    entry.oplog_index
                ));
            }
        }
    }

    fn check_finished_names_preceding_started(&self, violations: &mut Vec<String>) {
        let mut current: Option<&InvocationId> = None;
        let mut started = 0;
        let mut finished = 0;
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => {
                    current = started_invocation_id(&params.invocation);
                    started += usize::from(current.is_some());
                }
                PublicOplogEntry::AgentInvocationFinished(params) => {
                    let Some(id) = current else {
                        continue;
                    };
                    finished += 1;
                    if *id != params.invocation_id {
                        violations.push(format!(
                            "the AgentInvocationFinished at {} names {}, not the invocation {id} \
                             that started last",
                            entry.oplog_index, params.invocation_id
                        ));
                    }
                }
                _ => {}
            }
        }
        if started != finished {
            violations.push(format!(
                "{started} invocations with an ID start, but {finished} of them finish"
            ));
        }
    }

    fn check_nothing_after(
        &self,
        boundary: &Boundary,
        until: Until,
        forbid: Forbid,
        violations: &mut Vec<String>,
    ) {
        let boundary_position = match boundary {
            Boundary::LastFinished => self.last_position(|entry| {
                matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))
            }),
            Boundary::LastError => {
                self.last_position(|entry| matches!(entry, PublicOplogEntry::Error(_)))
            }
        };
        let Some(position) = boundary_position else {
            violations.push(format!("the oplog has no {boundary}"));
            return;
        };
        {
            let window = self.oplog[position + 1..].iter().take_while(|entry| {
                until == Until::End
                    || !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            });
            for entry in window {
                if forbid.forbids(&entry.entry) {
                    violations.push(format!(
                        "{} at {} comes after the {} at {}",
                        entry.entry.entry_type(),
                        entry.oplog_index,
                        self.oplog[position].entry.entry_type(),
                        self.oplog[position].oplog_index
                    ));
                }
            }
        }
    }

    fn check_invocation(&self, key: &Key, counts: &InvocationCounts, violations: &mut Vec<String>) {
        let mut current = false;
        let mut started = 0;
        let mut finished_in_segment = 0;
        let mut segments_finished = 0;
        let mut segment_has_finished = false;
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => {
                    current = key.matches(&params.invocation);
                    started += usize::from(current);
                    segment_has_finished = false;
                }
                PublicOplogEntry::AgentInvocationFinished(_) if current => {
                    finished_in_segment += 1;
                    if !segment_has_finished {
                        segments_finished += 1;
                        segment_has_finished = true;
                    }
                }
                _ => {}
            }
        }
        for (what, expected, actual) in [
            ("is started", counts.started, started),
            (
                "has AgentInvocationFinished entries in its segments",
                counts.finished_in_segment,
                finished_in_segment,
            ),
            (
                "has segments with an AgentInvocationFinished",
                counts.segments_finished,
                segments_finished,
            ),
        ] {
            if let Some(count) = expected
                && !count.accepts(actual)
            {
                violations.push(format!(
                    "invocation {key} {what} {actual} times, expected {count}"
                ));
            }
        }
    }

    fn check_serial(&self, violations: &mut Vec<String>) {
        let mut active: Option<OplogIndex> = None;
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(_) => {
                    if let Some(open) = active.replace(entry.oplog_index) {
                        violations.push(format!(
                            "AgentInvocationStarted at {} overlaps the invocation started at {open}",
                            entry.oplog_index
                        ));
                    }
                }
                PublicOplogEntry::AgentInvocationFinished(_) if active.take().is_none() => {
                    violations.push(format!(
                        "AgentInvocationFinished at {} has no open invocation",
                        entry.oplog_index
                    ));
                }
                _ => {}
            }
        }
        if let Some(open) = active {
            violations.push(format!("the invocation started at {open} is not finished"));
        }
    }

    fn check_calls_inside(&self, violations: &mut Vec<String>) {
        let mut seen_started = false;
        let mut between = false;
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(_) => {
                    seen_started = true;
                    between = false;
                }
                PublicOplogEntry::AgentInvocationFinished(_) => between = true,
                PublicOplogEntry::Start(_)
                | PublicOplogEntry::End(_)
                | PublicOplogEntry::Cancelled(_)
                    if seen_started && between =>
                {
                    violations.push(format!(
                        "{} at {} comes between invocations",
                        entry.entry.entry_type(),
                        entry.oplog_index
                    ))
                }
                _ => {}
            }
        }
    }

    fn check_closed_before_finished(&self, violations: &mut Vec<String>) {
        let mut open: Vec<OplogIndex> = Vec::new();
        for entry in self.oplog {
            match &entry.entry {
                PublicOplogEntry::Start(_) => open.push(entry.oplog_index),
                PublicOplogEntry::End(params) => open.retain(|start| *start != params.start_index),
                PublicOplogEntry::Cancelled(params) => {
                    open.retain(|start| *start != params.start_index)
                }
                PublicOplogEntry::AgentInvocationFinished(_) if !open.is_empty() => violations
                    .push(format!(
                        "the calls started at {open:?} are open at the AgentInvocationFinished \
                         at {}",
                        entry.oplog_index
                    )),
                _ => {}
            }
        }
    }

    fn last_position(&self, predicate: impl Fn(&PublicOplogEntry) -> bool) -> Option<usize> {
        self.oplog.iter().rposition(|entry| predicate(&entry.entry))
    }

    fn position(&self, entry: &PublicOplogEntryWithIndex) -> usize {
        self.oplog
            .iter()
            .position(|candidate| std::ptr::eq(candidate, entry))
            .expect("the entry belongs to the oplog")
    }
}

/// The rules that apply to the `Start` entries a [`Calls`] selects.
pub struct CallRules<'a> {
    rules: OplogRules<'a>,
    calls: Calls,
}

impl<'a> CallRules<'a> {
    /// Each selected `Start` has the terminals that `terminals` describes.
    pub fn each_has(self, terminals: Terminals) -> OplogRules<'a> {
        self.rules.with(Rule::CallTerminals(self.calls, terminals))
    }

    /// Each selected `Start` comes before the entry at `index`.
    pub fn each_before(self, index: OplogIndex) -> OplogRules<'a> {
        self.rules.with(Rule::CallsBefore(self.calls, index))
    }

    /// Each selected `Start` comes after the entry at `index`.
    pub fn each_after(self, index: OplogIndex) -> OplogRules<'a> {
        self.rules.with(Rule::CallsAfter(self.calls, index))
    }

    /// The number of selected `Start` entries is `count`. For [`Calls::at`], it is the number
    /// of listed indexes.
    pub fn count(self, count: Count) -> OplogRules<'a> {
        self.rules.with(Rule::CallsCount(self.calls, count))
    }

    /// The terminals that `terminals` counts, summed over the selected calls, match its count.
    pub fn total(self, terminals: Terminals) -> OplogRules<'a> {
        self.rules.with(Rule::CallsTotal(self.calls, terminals))
    }

    /// At least one selected call has the terminals that `terminals` describes.
    pub fn any_has(self, terminals: Terminals) -> OplogRules<'a> {
        self.rules.with(Rule::CallsAny(self.calls, terminals))
    }

    /// Each `End` and `Cancelled` of the selected calls has an oplog index below `index`.
    pub fn terminals_before(self, index: OplogIndex) -> OplogRules<'a> {
        self.rules
            .with(Rule::CallTerminalsBefore(self.calls, index))
    }
}

/// The rules that apply to the invocations a [`Key`] selects.
pub struct InvocationRules<'a> {
    rules: OplogRules<'a>,
    key: Key,
    counts: InvocationCounts,
}

#[derive(Default)]
struct InvocationCounts {
    started: Option<Count>,
    finished_in_segment: Option<Count>,
    segments_finished: Option<Count>,
}

impl<'a> InvocationRules<'a> {
    /// The number of `AgentInvocationStarted` entries of the key is `count`.
    pub fn started(mut self, count: Count) -> Self {
        self.counts.started = Some(count);
        self
    }

    /// The number of `AgentInvocationFinished` entries inside the key's segments is `count`. A
    /// segment runs from an `AgentInvocationStarted` of the key to the next
    /// `AgentInvocationStarted` of any invocation, and every `AgentInvocationFinished` in it
    /// counts, whatever invocation ID it names.
    pub fn finished_in_segment(mut self, count: Count) -> Self {
        self.counts.finished_in_segment = Some(count);
        self
    }

    /// The number of the key's segments that hold at least one `AgentInvocationFinished` is
    /// `count`: a second `Finished` in the same segment is not counted.
    pub fn segments_finished(mut self, count: Count) -> Self {
        self.counts.segments_finished = Some(count);
        self
    }

    /// Ends the invocation rule.
    pub fn and(self) -> OplogRules<'a> {
        self.rules.with(Rule::Invocation(self.key, self.counts))
    }
}

/// A selection of `Start` entries.
#[derive(Clone)]
pub struct Calls {
    description: String,
    predicate: StartPredicate,
    listed: Option<Vec<OplogIndex>>,
}

impl Calls {
    /// Every `Start`.
    pub fn all() -> Self {
        Self::matching("every Start", |_, _| true)
    }

    /// The `Start` entries of the host function `name`.
    pub fn named(name: impl Into<String>) -> Self {
        let name = name.into();
        Self::matching(name.clone(), move |_, start| start.function_name == name)
    }

    /// The `Start` entries whose function name ends with `suffix`.
    pub fn name_ends_with(suffix: impl Into<String>) -> Self {
        let suffix = suffix.into();
        Self::matching(format!("*{suffix}"), move |_, start| {
            start.function_name.ends_with(&suffix)
        })
    }

    /// The `golem::entity::invoke` `Start` entries that the entity of `kind` and `name` executes.
    pub fn entity(kind: PublicAgentEntityKind, name: impl Into<String>) -> Self {
        let name = name.into();
        Self::matching(format!("entity {kind:?} {name}"), move |entry, start| {
            start.function_name == "golem::entity::invoke"
                && matches!(&entry.attribution, PublicOplogEntryAttribution::Entity(context)
                    if context.invocation.entity.kind == kind
                        && context.invocation.entity.name == name)
        })
    }

    /// The `Start` entries after the entry at `index`.
    pub fn after(index: OplogIndex) -> Self {
        Self::matching(format!("Starts after {index}"), move |entry, _| {
            entry.oplog_index > index
        })
    }

    /// The `Start` entries before the entry at `index`.
    pub fn before(index: OplogIndex) -> Self {
        Self::matching(format!("Starts before {index}"), move |entry, _| {
            entry.oplog_index < index
        })
    }

    /// The `Start` entries that `predicate` accepts; `description` names them in failures.
    pub fn matching(
        description: impl Into<String>,
        predicate: impl Fn(&PublicOplogEntryWithIndex, &StartParams) -> bool + 'static,
    ) -> Self {
        Self {
            description: description.into(),
            predicate: Rc::new(predicate),
            listed: None,
        }
    }

    /// The calls whose `Start` has one of these indexes. A call rule counts the terminals of
    /// each listed index even when its `Start` is not in the oplog, as
    /// [`OplogView::call`] does.
    pub fn at(indexes: &[OplogIndex]) -> Self {
        let listed = indexes.to_vec();
        let selected = listed.clone();
        Self {
            description: format!("the calls at {listed:?}"),
            predicate: Rc::new(move |entry, _| selected.contains(&entry.oplog_index)),
            listed: Some(listed),
        }
    }

    /// The `Start` entries that this or `other` selects.
    pub fn or(self, other: Calls) -> Self {
        let (left, right) = (self.predicate, other.predicate);
        Self {
            description: format!("{} or {}", self.description, other.description),
            predicate: Rc::new(move |entry, start| left(entry, start) || right(entry, start)),
            listed: None,
        }
    }

    /// The `Start` entries that both this and `other` select.
    pub fn and(self, other: Calls) -> Self {
        let (left, right) = (self.predicate, other.predicate);
        Self {
            description: format!("{} and {}", self.description, other.description),
            predicate: Rc::new(move |entry, start| left(entry, start) && right(entry, start)),
            listed: None,
        }
    }

    /// The `Start` entries that this selects, except the one at `index`.
    pub fn except(self, index: OplogIndex) -> Self {
        let predicate = self.predicate;
        Self {
            description: format!("{} except {index}", self.description),
            predicate: Rc::new(move |entry, start| {
                entry.oplog_index != index && predicate(entry, start)
            }),
            listed: self
                .listed
                .map(|listed| listed.into_iter().filter(|start| *start != index).collect()),
        }
    }
}

impl fmt::Display for Calls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.description)
    }
}

/// How many terminals each selected `Start` has, and which entries count as one.
#[derive(Clone, Copy)]
pub struct Terminals {
    count: Count,
    ends_only: bool,
    cancelled_only: bool,
    no_cancelled: bool,
    after_start: bool,
}

impl Terminals {
    fn new(count: Count) -> Self {
        Self {
            count,
            ends_only: false,
            cancelled_only: false,
            no_cancelled: false,
            after_start: false,
        }
    }

    pub fn exactly(n: usize) -> Self {
        Self::new(Count::exactly(n))
    }

    pub fn at_most(n: usize) -> Self {
        Self::new(Count::at_most(n))
    }

    pub fn at_least(n: usize) -> Self {
        Self::new(Count::at_least(n))
    }

    pub fn none() -> Self {
        Self::new(Count::exactly(0))
    }

    /// Counts only `End` entries; a `Cancelled` is neither counted nor rejected.
    pub fn ends_only(mut self) -> Self {
        self.ends_only = true;
        self
    }

    /// Counts only `Cancelled` entries.
    pub fn cancelled_only(mut self) -> Self {
        self.cancelled_only = true;
        self
    }

    /// Also fails when the call has any `Cancelled`.
    pub fn no_cancelled(mut self) -> Self {
        self.no_cancelled = true;
        self
    }

    /// Counts only the terminals that come after the `Start` in the oplog.
    pub fn after_start(mut self) -> Self {
        self.after_start = true;
        self
    }
}

/// An accepted number of entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    Exactly(usize),
    AtMost(usize),
    AtLeast(usize),
}

impl Count {
    pub fn exactly(n: usize) -> Self {
        Self::Exactly(n)
    }

    pub fn at_most(n: usize) -> Self {
        Self::AtMost(n)
    }

    pub fn at_least(n: usize) -> Self {
        Self::AtLeast(n)
    }

    fn accepts(self, actual: usize) -> bool {
        match self {
            Self::Exactly(n) => actual == n,
            Self::AtMost(n) => actual <= n,
            Self::AtLeast(n) => actual >= n,
        }
    }
}

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exactly(n) => write!(f, "exactly {n}"),
            Self::AtMost(n) => write!(f, "at most {n}"),
            Self::AtLeast(n) => write!(f, "at least {n}"),
        }
    }
}

/// The entry after which a [`OplogRules::nothing_after`] window starts.
#[derive(Clone, Copy, Debug)]
pub enum Boundary {
    /// The last `AgentInvocationFinished` of any invocation. The rule fails when there is none.
    LastFinished,
    /// The last `Error` entry. The rule fails when there is none.
    LastError,
}

impl fmt::Display for Boundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LastFinished => f.write_str("AgentInvocationFinished"),
            Self::LastError => f.write_str("Error entry"),
        }
    }
}

/// Where a [`OplogRules::nothing_after`] window ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Until {
    /// At the end of the oplog.
    End,
    /// Before the next `AgentInvocationStarted`, or at the end of the oplog.
    NextInvocationStarted,
}

/// The entry kinds that a [`OplogRules::nothing_after`] window forbids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forbid {
    start: bool,
    end: bool,
    cancelled: bool,
}

impl Forbid {
    pub const END: Forbid = Forbid {
        start: false,
        end: true,
        cancelled: false,
    };
    pub const CANCELLED: Forbid = Forbid {
        start: false,
        end: false,
        cancelled: true,
    };
    pub const START_END: Forbid = Forbid {
        start: true,
        end: true,
        cancelled: false,
    };
    pub const START_END_CANCELLED: Forbid = Forbid {
        start: true,
        end: true,
        cancelled: true,
    };
}

impl Forbid {
    fn forbids(self, entry: &PublicOplogEntry) -> bool {
        match entry {
            PublicOplogEntry::Start(_) => self.start,
            PublicOplogEntry::End(_) => self.end,
            PublicOplogEntry::Cancelled(_) => self.cancelled,
            _ => false,
        }
    }
}

impl BitOr for Forbid {
    type Output = Forbid;

    fn bitor(self, other: Forbid) -> Forbid {
        Forbid {
            start: self.start || other.start,
            end: self.end || other.end,
            cancelled: self.cancelled || other.cancelled,
        }
    }
}

/// The invocations that an [`OplogRules::invocation`] rule selects.
#[derive(Clone)]
pub enum Key {
    /// Agent method invocations with this ID.
    Method(InvocationId),
    /// Invocations of any kind with this ID.
    Any(InvocationId),
    /// Agent method invocations with this ID of the method with this name.
    MethodWithName(InvocationId, String),
    /// The invocations that the predicate accepts; the string names them in failures.
    Matching(String, Rc<dyn Fn(&PublicAgentInvocation) -> bool>),
}

impl Key {
    /// The invocations that `predicate` accepts; `description` names them in failures.
    pub fn matching(
        description: impl Into<String>,
        predicate: impl Fn(&PublicAgentInvocation) -> bool + 'static,
    ) -> Self {
        Self::Matching(description.into(), Rc::new(predicate))
    }

    fn matches(&self, invocation: &PublicAgentInvocation) -> bool {
        let method = || match invocation {
            PublicAgentInvocation::AgentMethodInvocation(method) => Some(method),
            _ => None,
        };
        match self {
            Self::Method(id) => method().is_some_and(|method| method.invocation_id == *id),
            Self::Any(id) => started_invocation_id(invocation) == Some(id),
            Self::MethodWithName(id, name) => method()
                .is_some_and(|method| method.invocation_id == *id && method.method_name == *name),
            Self::Matching(_, predicate) => predicate(invocation),
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Method(id) => write!(f, "{id} (method)"),
            Self::Any(id) => write!(f, "{id}"),
            Self::MethodWithName(id, name) => write!(f, "{id} (method {name})"),
            Self::Matching(description, _) => f.write_str(description),
        }
    }
}

#[cfg(test)]
mod tests;
