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

//! The settlement walk under the waits that the invocation driver runs in the Store's event loop.

use super::*;
use crate::durable_host::tail_work::TailWorkTracker;
use crate::durable_host::{InvocationAttribution, InvocationKey, SettlementWalk};
use crate::worker::invocation::{BusyWaits, Stop, Wait, WaitFor, Waited, walked_or_idle};
use crate::worker::suspension::tests::drive_to_blocks;
use crate::worker::suspension::{OwnerSuspension, RuntimeStore};

use test_r::test;

type Run = WaitFor<Result<SettledAt, WorkerExecutorError>>;

#[derive(Debug, Clone, Copy)]
enum Driver {
    /// The invocation of a serial agent, which waits alone.
    Serial,
    /// The second invocation of a busy period. The export of the first one still runs, and a
    /// third one walks to its settlement and does not wait for other work.
    BusyPeriod,
}

/// Runs the event loop of `runtime` until `driver` stops for the walk.
async fn drive(
    driver: Driver,
    runtime: &Arc<RuntimeStore>,
    walk: &SettlementWalk,
    run: &mut Run,
) -> Waited {
    let tracker = TailWorkTracker::new();
    match driver {
        Driver::Serial => {
            drive_to_blocks(
                runtime,
                walked_or_idle(Some(runtime.clone()), tracker, walk.clone(), run),
            )
            .await
        }
        Driver::BusyPeriod => {
            let mut other_run: Run = Box::pin(std::future::pending());
            let mut terminal: WaitFor<
                Result<Option<(OplogIndex, OplogEntry)>, WorkerExecutorError>,
            > = Box::pin(std::future::pending());
            let other = SettlementWalk::new(
                replay_state_over(vec![
                    OplogEntry::recovery_succeeded(),
                    unpinned_invocation_started(),
                ])
                .await,
                OplogIndex::INITIAL,
                replayed_invocation_id(),
            );
            let waits = BusyWaits {
                waits: vec![
                    (0, Wait::Terminal(&mut terminal)),
                    (1, Wait::Walk(&mut other_run)),
                    (2, Wait::Walk(run)),
                ],
                draining: vec![],
                oldest_cancel_delivery: None,
                walks: vec![(1, other), (2, walk.clone())],
                reading: None,
                awaiting_idle: None,
            };
            let stop = drive_to_blocks(
                runtime,
                waits.stop(
                    runtime.clone(),
                    tracker,
                    InvocationAttribution::default(),
                    Box::pin(std::future::pending()),
                    std::future::pending::<()>(),
                ),
            )
            .await;
            match stop {
                Stop::Waited(2, waited) => waited,
                Stop::Waited(index, _) => panic!("stopped for the invocation at {index}"),
                _ => panic!("stopped for no invocation"),
            }
        }
    }
}

/// B walks to its settlement at 13 over two calls that the resumed work of A received, whose
/// delivery markers are at 9 and 12.
async fn walk_over_two_deliveries() -> (ReplayState, SettlementWalk, Run) {
    let rs = overlapping_replay_state_over(resumed_work_before_the_settlement(vec![
        anchored_start(2, 0),
        end_for(7, 41),
        delivered_for(7),
        anchored_start(2, 1),
        end_for(10, 42),
        delivered_for(10),
    ]))
    .await;
    let (_, anchor_b) = replay_until_only_resumed_work_is_left(&rs).await;
    let walk = SettlementWalk::new(rs.clone(), anchor_b, other_invocation_id());
    let run: Run = Box::pin(walk.clone().run());
    (rs, walk, run)
}

/// The work of A consumes the marker that the walk waited at after the driver saw the idle agent
/// and before it decides the walk. That idle does not reject the next marker, neither in the
/// decision nor in the next run of the event loop.
#[test]
#[test_r::timeout("30s")]
async fn the_driver_does_not_reject_a_marker_after_a_stale_idle() {
    for driver in [Driver::Serial, Driver::BusyPeriod] {
        let (rs, walk, mut run) = walk_over_two_deliveries().await;
        let runtime = RuntimeStore::new(OwnerSuspension::new());
        assert!(
            matches!(drive(driver, &runtime, &walk, &mut run).await, Waited::Idle),
            "{driver:?}"
        );

        let call = claim_anchored(&rs, 2, 0).await;
        rs.await_resolution(call).await.unwrap();
        consume_delivery(&rs, 7, 9).await;
        assert_eq!(walk.close_at_idle().await.unwrap(), None, "{driver:?}");

        let call = claim_anchored(&rs, 2, 1).await;
        rs.await_resolution(call).await.unwrap();
        let delivery = async {
            // The run looks again and finds the second marker, which A's work consumes only now.
            while walk.waits_at() != Some(OplogIndex::from_u64(12)) {
                tokio::task::yield_now().await;
            }
            consume_delivery(&rs, 10, 12).await;
        };
        let busy = runtime.external_activity();
        let (waited, ()) = tokio::join!(drive(driver, &runtime, &walk, &mut run), async {
            delivery.await;
            drop(busy);
        });
        match waited {
            Waited::Walked(settled) => assert_eq!(
                settled.unwrap(),
                SettledAt::Recorded(OplogIndex::from_u64(13)),
                "{driver:?}"
            ),
            _ => panic!("{driver:?}: the walk must reach the settlement"),
        }
    }
}

/// Nothing consumes the second marker, so the idle that the driver sees at that marker is a
/// divergence.
#[test]
#[test_r::timeout("30s")]
async fn the_driver_reports_an_unconsumed_marker_at_idle() {
    for driver in [Driver::Serial, Driver::BusyPeriod] {
        let (rs, walk, mut run) = walk_over_two_deliveries().await;
        let runtime = RuntimeStore::new(OwnerSuspension::new());
        let call = claim_anchored(&rs, 2, 0).await;
        rs.await_resolution(call).await.unwrap();
        consume_delivery(&rs, 7, 9).await;

        assert!(
            matches!(drive(driver, &runtime, &walk, &mut run).await, Waited::Idle),
            "{driver:?}"
        );
        let error = walk
            .close_at_idle()
            .await
            .expect_err("nothing can consume the marker of an idle agent");
        assert!(
            matches!(&error, WorkerExecutorError::UnexpectedOplogEntry { .. })
                && error.to_string().contains("CompletionDelivered")
                && error.to_string().contains("12"),
            "{driver:?}: {error}"
        );
    }
}

/// A blocked poll that finds both an idle agent and the end of a drain ends the drain first. The
/// walk that waits beside it is not decided in that run.
#[test]
#[test_r::timeout("30s")]
async fn a_busy_period_ends_a_drain_before_it_decides_a_walk() {
    let (_rs, walk, mut run) = walk_over_two_deliveries().await;
    let runtime = RuntimeStore::new(OwnerSuspension::new());
    let tracker = TailWorkTracker::new();
    let own = tracker.counting_on(&TailWorkTracker::new());
    let waits = BusyWaits {
        waits: vec![(1, Wait::Walk(&mut run))],
        draining: vec![(0, InvocationKey::Invocation(replayed_invocation_id()), own)],
        oldest_cancel_delivery: None,
        walks: vec![(1, walk)],
        reading: None,
        awaiting_idle: None,
    };
    let stop = drive_to_blocks(
        &runtime,
        waits.stop(
            runtime.clone(),
            tracker,
            InvocationAttribution::default(),
            Box::pin(std::future::pending()),
            std::future::pending::<()>(),
        ),
    )
    .await;
    assert!(matches!(stop, Stop::Drained(0)));
}
