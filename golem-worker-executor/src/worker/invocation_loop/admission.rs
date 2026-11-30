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

use crate::durable_host::replay_state::InvocationOverlap;
use golem_common::model::{PendingInvocationRef, Timestamp};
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
}

impl Occupancy {
    pub fn new(running: usize, background_work_active: bool) -> Self {
        match NonZeroUsize::new(running) {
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
        if occupancy == Occupancy::Idle {
            return None;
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
    use golem_common::model::InvocationId;
    use golem_common::model::OplogIndex;
    use golem_common::model::component::ComponentRevision;
    use test_r::test;
    use uuid::Uuid;

    fn pending(index: u64, not_before: Option<u64>) -> PendingInvocationRef {
        PendingInvocationRef {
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

    fn running(count: usize) -> Occupancy {
        Occupancy::new(count, false)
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
}
