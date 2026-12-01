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

//! Which pending invocation the invocation loop starts next.
//!
//! Pending invocations start in arrival order: the first due one decides, and while it waits no
//! later one starts. An invocation of an agent that is not serial starts while fewer than the
//! running bound run; a serial agent starts one only while it is idle. A manual update starts
//! only while the agent is idle, whatever its `serial` flag, so the invocations that arrive after
//! it wait for the update. Monthly caps are checked when the selected invocation starts
//! (`monthly_resource_admission`): a cap that suspends the agent leaves it pending.
//!
//! The constructor run and a snapshot load hold the admission gate on every agent, serial or
//! not: no invocation starts while they run, and the arriving ones stay pending. The constructor
//! run holds it until its result: after the constructor returns, its background work follows
//! the rules above. A constructor error is recorded only after its background work, so that
//! work holds the gate too. A snapshot load (on recovery, or the load of a snapshot-based manual
//! update) runs while the instance is prepared, before the loop selects any work, so the gate
//! needs no rule here.

use crate::durable_host::replay_state::InvocationOverlap;
use golem_common::model::{
    InvocationOperation, PendingInvocationRef, RunningInvocations, Timestamp,
};
use std::num::NonZeroUsize;

/// What the agent runs when the loop selects its next work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occupancy {
    /// No invocation runs and no background work is active.
    Idle,
    /// No invocation runs, but background work of an invocation that returned is active.
    BackgroundWork,
    /// This many invocations run: they started and have not returned their result.
    Running(NonZeroUsize),
    /// The constructor run started and has no result yet.
    Constructing,
}

impl Occupancy {
    /// The occupancy of an agent whose `running` invocations are folded from its oplog.
    pub fn new(running: &RunningInvocations, background_work_active: bool) -> Self {
        if running
            .executing()
            .any(|running| running.request().operation == Some(InvocationOperation::Constructor))
        {
            return Self::Constructing;
        }
        match NonZeroUsize::new(running.executing().count()) {
            Some(running) => Self::Running(running),
            None if background_work_active => Self::BackgroundWork,
            None => Self::Idle,
        }
    }
}

/// Why the first due pending invocation does not start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionWait {
    /// The running bound is full.
    RunningBoundFull,
    /// The agent is serial and not idle.
    SerialAgentBusy,
    /// The invocation is a manual update, and the agent is not idle.
    UpdateWaitsForIdle,
    /// The constructor run has no result yet.
    ConstructorRuns,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Admission<'a> {
    /// Start this pending invocation.
    Start(&'a PendingInvocationRef),
    /// The first due pending invocation waits, and every later one with it.
    Wait(AdmissionWait),
    /// No pending invocation is due.
    NothingDue,
}

/// The admission rules of one agent instance: the running bound, and whether the agent type of
/// the running component revision is serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    running_bound: NonZeroUsize,
    overlap: InvocationOverlap,
}

impl AdmissionPolicy {
    pub fn new(running_bound: NonZeroUsize, overlap: InvocationOverlap) -> Self {
        Self {
            running_bound,
            overlap,
        }
    }

    /// Whether the invocations of the agent may overlap: its agent type is not serial.
    pub fn overlapping(&self) -> bool {
        self.overlap == InvocationOverlap::Overlapping
    }

    /// The pending invocation to start next. `pending` is in arrival order.
    pub fn next<'a>(
        &self,
        pending: &'a [PendingInvocationRef],
        occupancy: Occupancy,
        now: Timestamp,
    ) -> Admission<'a> {
        let Some(first_due) = pending.iter().find(|pending| pending.is_due(now)) else {
            return Admission::NothingDue;
        };
        match self.wait(first_due, occupancy) {
            Some(wait) => Admission::Wait(wait),
            None => Admission::Start(first_due),
        }
    }

    fn wait(&self, pending: &PendingInvocationRef, occupancy: Occupancy) -> Option<AdmissionWait> {
        match occupancy {
            Occupancy::Idle => return None,
            Occupancy::Constructing => return Some(AdmissionWait::ConstructorRuns),
            Occupancy::BackgroundWork | Occupancy::Running(_) => {}
        }
        if pending.is_manual_update() {
            return Some(AdmissionWait::UpdateWaitsForIdle);
        }
        match (self.overlap, occupancy) {
            (InvocationOverlap::Serial, _) => Some(AdmissionWait::SerialAgentBusy),
            (InvocationOverlap::Overlapping, Occupancy::Running(running))
                if running >= self.running_bound =>
            {
                Some(AdmissionWait::RunningBoundFull)
            }
            (InvocationOverlap::Overlapping, _) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::{
        InvocationEnd, InvocationId, InvocationRequestRef, InvocationResultPosition, OplogIndex,
    };
    use test_r::test;
    use uuid::Uuid;

    fn pending(index: u64, not_before: Option<u64>) -> PendingInvocationRef {
        PendingInvocationRef {
            ancestors_here: Default::default(),
            timestamp: Timestamp::from(1000),
            not_before: not_before.map(Timestamp::from),
            oplog_index: OplogIndex::from_u64(index),
            idempotency_key: Some(InvocationId(Uuid::from_u128(index as u128))),
            manual_update_target_revision: None,
            operation: None,
        }
    }

    fn manual_update(index: u64) -> PendingInvocationRef {
        PendingInvocationRef {
            idempotency_key: None,
            manual_update_target_revision: Some(ComponentRevision::INITIAL),
            ..pending(index, None)
        }
    }

    /// Running invocations that started at the indices from 1 on, one per operation.
    fn started_invocations(operations: &[InvocationOperation]) -> RunningInvocations {
        let mut running = RunningInvocations::default();
        for (index, operation) in (1..).zip(operations) {
            running.start(
                InvocationId(Uuid::from_u128(index as u128)),
                InvocationRequestRef {
                    index: OplogIndex::from_u64(index),
                    accepted_at: Timestamp::from(1000),
                    operation: Some(operation.clone()),
                },
                Timestamp::from(1000),
            );
        }
        running
    }

    /// Records the result of the running invocation that started at `index`, to settle later.
    fn return_result(running: &mut RunningInvocations, index: u64) {
        running.end(
            &InvocationId(Uuid::from_u128(index as u128)),
            Some(InvocationResultPosition {
                terminal: OplogIndex::from_u64(index + 10),
                request: Some(OplogIndex::from_u64(index)),
                end: InvocationEnd::Completed,
                operation: None,
                accepted_at: None,
                changed_at: Timestamp::from(1500),
            }),
        );
    }

    fn method() -> InvocationOperation {
        InvocationOperation::Method("work".to_string())
    }

    fn running(count: usize) -> Occupancy {
        Occupancy::new(&started_invocations(&vec![method(); count]), false)
    }

    const NOW: u64 = 2000;

    fn started(admission: Admission<'_>) -> Option<u64> {
        match admission {
            Admission::Start(pending) => Some(pending.oplog_index.as_u64()),
            _ => None,
        }
    }

    #[test]
    fn a_non_serial_agent_starts_invocations_under_the_running_bound() {
        let policy = AdmissionPolicy::new(
            NonZeroUsize::new(3).unwrap(),
            InvocationOverlap::Overlapping,
        );
        let queue = [pending(5, None), pending(6, None)];
        let now = Timestamp::from(NOW);
        for occupancy in [
            Occupancy::Idle,
            Occupancy::BackgroundWork,
            running(1),
            running(2),
        ] {
            assert_eq!(
                started(policy.next(&queue, occupancy, now)),
                Some(5),
                "{occupancy:?}"
            );
        }
        assert_eq!(
            policy.next(&queue, running(3), now),
            Admission::Wait(AdmissionWait::RunningBoundFull)
        );
        assert_eq!(
            policy.next(&queue, running(4), now),
            Admission::Wait(AdmissionWait::RunningBoundFull)
        );
    }

    #[test]
    fn a_serial_agent_starts_an_invocation_only_while_idle() {
        let policy =
            AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), InvocationOverlap::Serial);
        let queue = [pending(5, None)];
        let now = Timestamp::from(NOW);
        assert_eq!(started(policy.next(&queue, Occupancy::Idle, now)), Some(5));
        for occupancy in [Occupancy::BackgroundWork, running(1)] {
            assert_eq!(
                policy.next(&queue, occupancy, now),
                Admission::Wait(AdmissionWait::SerialAgentBusy),
                "{occupancy:?}"
            );
        }
    }

    #[test]
    fn invocations_start_in_arrival_order_and_a_waiting_one_holds_the_later_ones() {
        let policy = AdmissionPolicy::new(
            NonZeroUsize::new(2).unwrap(),
            InvocationOverlap::Overlapping,
        );
        let now = Timestamp::from(NOW);
        // A scheduled invocation that is not due yet does not hold the ones behind it.
        let queue = [
            pending(4, Some(NOW + 1)),
            pending(5, None),
            pending(6, None),
        ];
        assert_eq!(started(policy.next(&queue, running(1), now)), Some(5));
        assert_eq!(
            started(policy.next(&queue, running(1), Timestamp::from(NOW + 1))),
            Some(4)
        );
        // A manual update waits for idle; the invocation that arrived after it waits with it,
        // although the running bound has room for it.
        let queue = [manual_update(5), pending(6, None)];
        assert_eq!(
            policy.next(&queue, running(1), now),
            Admission::Wait(AdmissionWait::UpdateWaitsForIdle)
        );
        assert_eq!(
            policy.next(&queue, Occupancy::BackgroundWork, now),
            Admission::Wait(AdmissionWait::UpdateWaitsForIdle)
        );
        assert_eq!(started(policy.next(&queue, Occupancy::Idle, now)), Some(5));
        assert_eq!(
            policy.next(&[pending(4, Some(NOW + 1))], Occupancy::Idle, now),
            Admission::NothingDue
        );
    }

    #[test]
    fn the_constructor_run_holds_the_gate_on_every_agent_until_its_result() {
        let now = Timestamp::from(NOW);
        let queue = [pending(5, None)];
        let mut constructing = started_invocations(&[InvocationOperation::Constructor]);
        for overlap in [InvocationOverlap::Overlapping, InvocationOverlap::Serial] {
            let policy = AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), overlap);
            for background_work_active in [false, true] {
                assert_eq!(
                    policy.next(
                        &queue,
                        Occupancy::new(&constructing, background_work_active),
                        now
                    ),
                    Admission::Wait(AdmissionWait::ConstructorRuns),
                    "{overlap:?}"
                );
            }
            assert_eq!(
                policy.next(
                    &[manual_update(5)],
                    Occupancy::new(&constructing, false),
                    now
                ),
                Admission::Wait(AdmissionWait::ConstructorRuns),
                "{overlap:?}"
            );
        }

        // After the constructor returns, its background work follows the ordinary rules.
        return_result(&mut constructing, 1);
        let background = Occupancy::new(&constructing, true);
        assert_eq!(background, Occupancy::BackgroundWork);
        let overlapping = AdmissionPolicy::new(
            NonZeroUsize::new(32).unwrap(),
            InvocationOverlap::Overlapping,
        );
        assert_eq!(started(overlapping.next(&queue, background, now)), Some(5));
        let serial =
            AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), InvocationOverlap::Serial);
        assert_eq!(
            serial.next(&queue, background, now),
            Admission::Wait(AdmissionWait::SerialAgentBusy)
        );
        assert_eq!(
            started(serial.next(&queue, Occupancy::new(&constructing, false), now)),
            Some(5)
        );
    }
}
