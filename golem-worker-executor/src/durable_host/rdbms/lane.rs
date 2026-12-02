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

//! The operation lane of one RDBMS resource: a connection, a transaction or a result stream.
//!
//! The guest may issue several operations on one resource from concurrent tasks; the lane lets
//! one of them run at a time, in the order the guest issued them. An operation takes its
//! [`LaneTicket`] synchronously when the guest issues it, so the order is the guest's issue
//! order, which replay reproduces. It is not the order of the operations' `Start` entries:
//! those are appended by spawned tasks and can be recorded in another order.
//!
//! The first ticket in the lane holds the turn. [`LaneTicket::ready`] waits for the turn and
//! turns the ticket into a [`LaneLease`]. Dropping a ticket or a lease gives up its place, and
//! the next ticket gets the turn. Dropping a waiting ticket withdraws an operation that never
//! ran; dropping a ticket in replay releases an operation whose recorded terminal makes it run
//! no more. A lease can outlive the operation that took it, as the lease of a result stream that
//! keeps its transaction busy until the stream ends.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::oneshot;

/// The operation lane of one resource. Clones share the lane.
#[derive(Clone, Default)]
pub struct OpLane {
    state: Arc<Mutex<LaneState>>,
}

#[derive(Default)]
struct LaneState {
    next_id: u64,
    places: VecDeque<Place>,
}

struct Place {
    id: u64,
    turn: Option<oneshot::Sender<()>>,
}

impl LaneState {
    fn give_turn_to_first(&mut self) {
        if let Some(first) = self.places.front_mut()
            && let Some(turn) = first.turn.take()
        {
            let _ = turn.send(());
        }
    }

    fn leave(&mut self, id: u64) {
        let had_turn = self.places.front().is_some_and(|place| place.id == id);
        self.places.retain(|place| place.id != id);
        if had_turn {
            self.give_turn_to_first();
        }
    }
}

impl OpLane {
    /// Takes the next place in the lane.
    pub fn ticket(&self) -> LaneTicket {
        let mut state = lock(&self.state);
        let id = state.next_id;
        state.next_id += 1;
        let (turn, receiver) = oneshot::channel();
        state.places.push_back(Place {
            id,
            turn: Some(turn),
        });
        state.give_turn_to_first();
        LaneTicket {
            place: PlaceGuard {
                state: self.state.clone(),
                id,
            },
            turn: receiver,
        }
    }
}

/// A place in an [`OpLane`]. Dropping it gives the place up.
pub struct LaneTicket {
    place: PlaceGuard,
    turn: oneshot::Receiver<()>,
}

impl LaneTicket {
    /// Waits until every ticket taken before this one has given up its place. Dropping the
    /// returned future gives the place up, as dropping the ticket does.
    pub async fn ready(mut self) -> LaneLease {
        // The sender lives in this ticket's place, which only `self.place` removes, so the turn
        // always arrives.
        let _ = (&mut self.turn).await;
        LaneLease { _place: self.place }
    }
}

/// The turn in an [`OpLane`]. Dropping it passes the turn to the next ticket.
pub struct LaneLease {
    _place: PlaceGuard,
}

struct PlaceGuard {
    state: Arc<Mutex<LaneState>>,
    id: u64,
}

impl Drop for PlaceGuard {
    fn drop(&mut self) {
        lock(&self.state).leave(self.id);
    }
}

/// Locks the lane. The executor aborts on a panic, so no holder of this lock can poison it.
fn lock(state: &Mutex<LaneState>) -> MutexGuard<'_, LaneState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::pin::pin;
    use std::sync::Mutex as StdMutex;
    use test_r::test;

    fn granted<F: Future<Output = LaneLease>>(ready: std::pin::Pin<&mut F>) -> Option<LaneLease> {
        ready.now_or_never()
    }

    #[test]
    async fn operations_run_one_at_a_time_in_ticket_order() {
        let lane = OpLane::default();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let tickets = (0..3).map(|_| lane.ticket()).collect::<Vec<_>>();

        // Start the operations in the reverse of their ticket order.
        let mut handles = Vec::new();
        for (index, ticket) in tickets.into_iter().enumerate().rev() {
            let log = log.clone();
            handles.push(tokio::spawn(async move {
                let lease = ticket.ready().await;
                log.lock().unwrap().push(("start", index));
                tokio::task::yield_now().await;
                log.lock().unwrap().push(("end", index));
                drop(lease);
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                ("start", 0),
                ("end", 0),
                ("start", 1),
                ("end", 1),
                ("start", 2),
                ("end", 2),
            ]
        );
    }

    #[test]
    async fn the_turn_passes_on_only_when_the_lease_ends() {
        let lane = OpLane::default();
        let first = lane.ticket().ready().await;
        let mut second = pin!(lane.ticket().ready());
        let mut third = pin!(lane.ticket().ready());
        assert!(granted(second.as_mut()).is_none());

        drop(first);
        let second = granted(second.as_mut()).expect("the second ticket gets the turn");
        assert!(granted(third.as_mut()).is_none());

        drop(second);
        assert!(granted(third.as_mut()).is_some());
    }

    #[test]
    async fn a_withdrawn_waiter_never_gets_the_turn_and_keeps_no_one_waiting() {
        let lane = OpLane::default();
        let first = lane.ticket().ready().await;
        let withdrawn = lane.ticket();
        let third = lane.ticket();

        let mut withdrawn_ready = Box::pin(withdrawn.ready());
        let mut third = pin!(third.ready());
        assert!(granted(withdrawn_ready.as_mut()).is_none());

        // The guest drops the waiting operation.
        drop(withdrawn_ready);
        assert!(granted(third.as_mut()).is_none());

        drop(first);
        assert!(granted(third.as_mut()).is_some());
    }

    #[test]
    async fn a_turn_handed_to_a_dropped_waiter_passes_on() {
        let lane = OpLane::default();
        let first = lane.ticket().ready().await;
        let second = lane.ticket();
        let mut third = pin!(lane.ticket().ready());

        // The second ticket gets the turn but is dropped before it observes it.
        drop(first);
        drop(second);
        assert!(granted(third.as_mut()).is_some());
    }

    #[test]
    async fn a_released_ticket_passes_the_turn_without_running() {
        let lane = OpLane::default();
        // In replay, the first operation's recorded terminal is known before it gets the turn,
        // and its delivery to the guest is still pending; the incomplete second one runs live.
        let completed = lane.ticket();
        let mut incomplete = pin!(lane.ticket().ready());
        assert!(granted(incomplete.as_mut()).is_none());

        drop(completed);
        assert!(granted(incomplete.as_mut()).is_some());
    }

    #[test]
    async fn a_ticket_released_behind_the_turn_keeps_the_order_of_the_others() {
        let lane = OpLane::default();
        let first = lane.ticket().ready().await;
        let released = lane.ticket();
        let mut third = pin!(lane.ticket().ready());
        let mut fourth = pin!(lane.ticket().ready());

        drop(released);
        assert!(granted(third.as_mut()).is_none());

        drop(first);
        let third = granted(third.as_mut()).expect("the third ticket is next");
        assert!(granted(fourth.as_mut()).is_none());
        drop(third);
        assert!(granted(fourth.as_mut()).is_some());
    }

    #[test]
    async fn separate_lanes_do_not_wait_for_each_other() {
        let connection_a = OpLane::default();
        let connection_b = OpLane::default();
        let _held = connection_a.ticket().ready().await;
        let mut other = pin!(connection_b.ticket().ready());
        assert!(granted(other.as_mut()).is_some());
    }

    #[test]
    async fn a_lease_kept_by_a_stream_keeps_the_lane_busy_until_the_stream_ends() {
        let transaction = OpLane::default();
        // The statement that opens the stream takes the turn; the stream keeps the lease after
        // the statement returned.
        let stream_lease = transaction.ticket().ready().await;
        let mut statement = pin!(transaction.ticket().ready());
        let mut commit = pin!(transaction.ticket().ready());
        assert!(granted(statement.as_mut()).is_none());

        drop(stream_lease);
        let statement = granted(statement.as_mut()).expect("the statement runs after the stream");
        assert!(granted(commit.as_mut()).is_none());
        drop(statement);
        assert!(granted(commit.as_mut()).is_some());
    }

    #[test]
    async fn a_waiter_wakes_when_the_turn_arrives() {
        let lane = OpLane::default();
        let first = lane.ticket().ready().await;
        let second = lane.ticket();
        let waiter = tokio::spawn(second.ready().map(|_lease| ()));
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the waiter wakes")
            .unwrap();
    }
}
