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

use golem_common::model::caller::Caller;
use uuid::Uuid;

use golem_common::model::InvocationId;

use super::*;
use golem_common::model::oplog::AgentError;
use golem_common::model::{AssistedSelection, IdempotencyKey, UsableAutomaticSnapshot};
use golem_common::schema::SchemaValue;
use golem_service_base::error::worker_executor::OplogFailure;
use test_r::test;

fn accounting_tracker(saved: u64, current: u64) -> LinearMemoryTracker {
    let tracker = instantiating_accounting_tracker(saved, current);
    tracker.reconcile(current, Instant::now());
    tracker
}

fn instantiating_accounting_tracker(saved: u64, current: u64) -> LinearMemoryTracker {
    let tracker = LinearMemoryTracker::new(
        saved,
        saved,
        AgentMode::Durable,
        true,
        false,
        Arc::new(crate::services::resource_limits::AtomicResourceEntry::new(
            0, 200, 0, 0, 0,
        )),
        Arc::new(StdMutex::new(MemoryGrant::inert(saved))),
        Instant::now(),
    );
    tracker
        .prepare_unshared_growth(0, current as usize)
        .unwrap();
    tracker.grow(current, Instant::now());
    tracker
}

#[test]
async fn accounting_finalization_joins_baseline_and_survives_cancellation() {
    use tokio::sync::oneshot;

    for saved in [40, 80] {
        for later in [0, 20] {
            let accounting = residency::MemoryAccounting::default();
            let tracker = instantiating_accounting_tracker(saved, 40);
            let entries = StdMutex::new(Vec::new());
            let (baseline_done, baseline_receipt) = oneshot::channel();
            let mut baseline = Box::pin(accounting.reconcile(&tracker, false, |bytes| {
                entries.lock().unwrap().push((true, bytes));
                baseline_receipt
            }));
            assert_eq!(futures::poll!(&mut baseline).is_pending(), saved != 40);
            drop(baseline);
            tracker.grow_and_record(later, Instant::now(), |_| panic!("initializer hint"));
            let (final_done, final_receipt) = oneshot::channel();
            let mut finalize =
                Box::pin(
                    accounting.finalize_instantiation(&tracker, 40 + later, |delta| {
                        entries.lock().unwrap().push((false, delta));
                        final_receipt
                    }),
                );
            if saved != 40 {
                assert!(futures::poll!(&mut finalize).is_pending());
                assert_eq!(*entries.lock().unwrap(), vec![(true, 40)]);
                baseline_done.send(Ok(())).unwrap();
            }
            assert_eq!(futures::poll!(&mut finalize).is_pending(), later > 0);
            drop(finalize);
            let expected = if later == 0 {
                vec![]
            } else {
                vec![(false, later)]
            };
            assert_eq!(
                entries
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .filter(|(absolute, _)| !absolute)
                    .collect::<Vec<_>>(),
                expected
            );
            let mut retry = Box::pin(accounting.finalize_instantiation(
                &tracker,
                40 + later,
                |_| panic!("initializer delta recorded twice"),
            ));
            if later > 0 {
                assert!(futures::poll!(&mut retry).is_pending());
                drop(retry);
                let mut reset = Box::pin(accounting.reconcile(&tracker, true, |bytes| {
                    assert_eq!(bytes, 40 + later);
                    entries.lock().unwrap().push((true, bytes));
                    let (done, receipt) = oneshot::channel();
                    done.send(Ok(())).unwrap();
                    receipt
                }));
                assert!(futures::poll!(&mut reset).is_pending());
                final_done.send(Ok(())).unwrap();
                reset.await.unwrap();
                accounting
                    .finalize_instantiation(&tracker, 40 + later, |_| {
                        panic!("reset repeated initializer delta")
                    })
                    .await
                    .unwrap();
            } else {
                retry.await.unwrap();
            }
            tracker.switch_to_live();
            tracker.grow_and_record(7, Instant::now(), |delta| {
                entries.lock().unwrap().push((false, delta));
            });
            let persisted =
                entries
                    .lock()
                    .unwrap()
                    .iter()
                    .fold(
                        saved,
                        |total, &(absolute, bytes)| {
                            if absolute { bytes } else { total + bytes }
                        },
                    );
            assert_eq!(persisted, 47 + later);
            assert_eq!(tracker.current_bytes(), persisted);
        }
    }
}

#[test]
async fn accounting_finalization_failure_remains_authoritative() {
    use tokio::sync::oneshot;

    for fail_baseline in [false, true] {
        for dropped in [false, true] {
            let accounting = residency::MemoryAccounting::default();
            let tracker = instantiating_accounting_tracker(80, 40);
            let (done, receipt) = oneshot::channel();
            if fail_baseline {
                let mut baseline = Box::pin(accounting.reconcile(&tracker, false, |_| receipt));
                assert!(futures::poll!(&mut baseline).is_pending());
                drop(baseline);
            } else {
                accounting
                    .reconcile(&tracker, false, |_| {
                        let (done, receipt) = oneshot::channel();
                        done.send(Ok(())).unwrap();
                        receipt
                    })
                    .await
                    .unwrap();
                let mut finalize =
                    Box::pin(accounting.finalize_instantiation(&tracker, 60, |_| receipt));
                assert!(futures::poll!(&mut finalize).is_pending());
                drop(finalize);
            }
            if dropped {
                drop(done);
            } else {
                done.send(Err(WorkerExecutorError::runtime(
                    "refused accounting commit",
                )))
                .unwrap();
            }
            let error = accounting
                .finalize_instantiation(&tracker, 60, |_| panic!("lost failed receipt"))
                .await
                .unwrap_err();
            for reset in [false, true] {
                assert_eq!(
                    accounting
                        .reconcile(&tracker, reset, |_| panic!("lost failed receipt"))
                        .await
                        .unwrap_err()
                        .to_string(),
                    error.to_string()
                );
            }
            let replacement = instantiating_accounting_tracker(80, 30);
            accounting
                .finalize_instantiation(&replacement, 30, |_| panic!("pure replay delta"))
                .await
                .unwrap();
            assert_eq!(replacement.current_bytes(), 30);
        }
    }
}

#[test]
async fn accounting_initializer_baseline_survives_cancellation_and_reset() {
    use tokio::sync::oneshot;

    for reset in [false, true] {
        let accounting = residency::MemoryAccounting::default();
        let tracker = instantiating_accounting_tracker(20, 40);
        let entries = Arc::new(StdMutex::new(Vec::new()));
        let (sender, receipt) = oneshot::channel();
        let captured = entries.clone();
        let mut first = Box::pin(accounting.reconcile(&tracker, false, |bytes| {
            captured.lock().unwrap().push(bytes);
            receipt
        }));
        assert!(futures::poll!(&mut first).is_pending());
        drop(first);
        tracker.grow_and_record(7, Instant::now(), |_| panic!("premature growth hint"));
        let mut retry = Box::pin(accounting.reconcile(&tracker, reset, |bytes| {
            assert!(reset, "retry must join the original baseline");
            entries.lock().unwrap().push(bytes);
            let (sender, receipt) = oneshot::channel();
            sender.send(Ok(())).unwrap();
            receipt
        }));
        assert!(futures::poll!(&mut retry).is_pending());
        assert_eq!(*entries.lock().unwrap(), vec![40]);
        sender.send(Ok(())).unwrap();
        retry.await.unwrap();
        tracker.switch_to_live();
        tracker.grow_and_record(11, Instant::now(), |_| panic!("premature growth hint"));
        let delta = tracker.reconcile(58, Instant::now());
        assert_eq!(delta, if reset { 11 } else { 18 });
        assert_eq!(entries.lock().unwrap().last().unwrap() + delta, 58);
    }
    for dropped in [false, true] {
        let accounting = residency::MemoryAccounting::default();
        let tracker = instantiating_accounting_tracker(20, 40);
        let (sender, receipt) = oneshot::channel();
        let mut first = Box::pin(accounting.reconcile(&tracker, false, |_| receipt));
        assert!(futures::poll!(&mut first).is_pending());
        drop(first);
        tracker.grow_and_record(7, Instant::now(), |_| panic!("premature growth hint"));
        if dropped {
            drop(sender);
        } else {
            sender
                .send(Err(WorkerExecutorError::runtime(
                    "refused initializer baseline",
                )))
                .unwrap();
        }
        for reset in [false, true] {
            assert!(
                accounting
                    .reconcile(&tracker, reset, |_| panic!("failed receipt was lost"))
                    .await
                    .is_err()
            );
        }
    }
}

#[test]
async fn accounting_cutover_captures_growth_and_survives_publisher_cancellation() {
    use tokio::sync::oneshot;

    for saved in [40, 80] {
        let accounting = residency::MemoryAccounting::default();
        let tracker = accounting_tracker(saved, 40);
        let entries = Arc::new(StdMutex::new(Vec::new()));
        let (release, gate) = oneshot::channel();
        let baseline_entries = entries.clone();
        let mut publication = Box::pin(accounting.reconcile(&tracker, false, move |bytes| {
            baseline_entries.lock().unwrap().push((true, bytes));
            gate
        }));
        assert_eq!(futures::poll!(&mut publication).is_pending(), saved != 40);
        tracker.grow_and_record(20, Instant::now(), |delta| {
            entries.lock().unwrap().push((false, delta));
        });
        drop(publication);
        let tracker_clone = tracker.clone();
        let mut retry = Box::pin(accounting.reconcile(&tracker_clone, false, |_| {
            panic!("a second publisher must join the existing cutover")
        }));
        if saved != 40 {
            assert!(futures::poll!(&mut retry).is_pending());
            release.send(Ok(())).unwrap();
        }
        retry.await.unwrap();
        tracker.switch_to_live();
        tracker.grow_and_record(7, Instant::now(), |delta| {
            entries.lock().unwrap().push((false, delta));
        });
        let entries = entries.lock().unwrap();
        let mut persisted = saved;
        for &(absolute, bytes) in entries.iter() {
            if absolute {
                persisted = bytes;
            } else {
                persisted += bytes;
            }
        }
        assert_eq!(persisted, 67);
        assert_eq!(tracker.current_bytes(), 67);
        assert_eq!(
            entries.iter().filter(|(absolute, _)| *absolute).count(),
            usize::from(saved != 40)
        );
        assert_eq!(
            entries
                .iter()
                .filter(|(absolute, _)| !*absolute)
                .map(|(_, bytes)| *bytes)
                .collect::<Vec<_>>(),
            vec![20, 7]
        );
    }
}

#[test]
async fn accounting_commit_failure_remains_a_publication_barrier() {
    use tokio::sync::oneshot;

    for dropped_receipt in [false, true] {
        let accounting = residency::MemoryAccounting::default();
        let tracker = accounting_tracker(80, 40);
        let (sender, receipt) = oneshot::channel();
        if dropped_receipt {
            drop(sender);
        } else {
            sender
                .send(Err(WorkerExecutorError::runtime("refused commit")))
                .unwrap();
        }
        let failure = accounting
            .reconcile(&tracker, false, |_| receipt)
            .await
            .unwrap_err();
        for reset in [false, true] {
            let repeated = accounting
                .reconcile(&tracker, reset, |_| {
                    panic!("a refused commit must remain authoritative")
                })
                .await
                .unwrap_err();
            assert_eq!(failure.to_string(), repeated.to_string());
        }
        // A replacement Store must neither inherit the failure nor erase the old Store's receipt.
        let replacement = accounting_tracker(80, 32);
        accounting
            .reconcile(&replacement, false, |bytes| {
                assert_eq!(bytes, 32);
                let (sender, receipt) = oneshot::channel();
                sender.send(Ok(())).unwrap();
                receipt
            })
            .await
            .unwrap();
        assert!(
            accounting
                .reconcile(&tracker, false, |_| panic!("old failure was lost"))
                .await
                .is_err()
        );
    }
}

#[test]
async fn accounting_reset_joins_prior_commit_without_blocking_a_new_store() {
    use tokio::sync::oneshot;

    let accounting = residency::MemoryAccounting::default();
    let tracker = accounting_tracker(80, 40);
    let (sender, receipt) = oneshot::channel();
    let mut first = Box::pin(accounting.reconcile(&tracker, false, |_| receipt));
    assert!(futures::poll!(&mut first).is_pending());
    drop(first);
    let replacement = accounting_tracker(80, 32);
    let mut replacement_publish = Box::pin(accounting.reconcile(&replacement, false, |_| {
        let (sender, receipt) = oneshot::channel();
        sender.send(Ok(())).unwrap();
        receipt
    }));
    assert!(matches!(
        futures::poll!(&mut replacement_publish),
        std::task::Poll::Ready(Ok(()))
    ));
    let resets = std::sync::atomic::AtomicUsize::new(0);
    let (reset_sender, reset_receipt) = oneshot::channel();
    tracker.grow(3, Instant::now());
    let mut reset = Box::pin(accounting.reconcile(&tracker, true, |bytes| {
        assert_eq!(bytes, 43);
        resets.fetch_add(1, Ordering::SeqCst);
        reset_receipt
    }));
    assert!(futures::poll!(&mut reset).is_pending());
    assert_eq!(resets.load(Ordering::SeqCst), 0);
    sender.send(Ok(())).unwrap();
    assert!(futures::poll!(&mut reset).is_pending());
    assert_eq!(resets.load(Ordering::SeqCst), 1);
    drop(reset);
    let mut join = Box::pin(accounting.reconcile(&tracker, false, |_| panic!("reset was lost")));
    assert!(futures::poll!(&mut join).is_pending());
    reset_sender.send(Ok(())).unwrap();
    join.await.unwrap();
}

/// How long a reconciliation may take once nothing that it waits for is held.
const RECONCILIATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Recovery reconciles while it holds the Store, so nothing polls the replaying accessor futures
/// that called before it. Recovery must finish although those callers stay unpolled.
#[test]
async fn owned_reconciliation_finishes_while_earlier_callers_are_not_polled() {
    use tokio::sync::oneshot;

    let accounting = Arc::new(residency::MemoryAccounting::default());
    let owner_tasks = tasks::WorkerTasks::default();
    let fence = tasks::RuntimeAppendTasks::default();
    let tracker = accounting_tracker(80, 40);
    let (baseline_entered, baseline_enqueued) = oneshot::channel();
    let (baseline_done, baseline_receipt) = oneshot::channel();
    let mut baseline = Box::pin(accounting.reconcile_on_owned_task(
        &owner_tasks,
        &fence,
        &tracker,
        false,
        move |bytes| {
            baseline_entered.send(bytes).unwrap();
            baseline_receipt
        },
    ));
    assert!(futures::poll!(&mut baseline).is_pending());
    assert_eq!(
        baseline_enqueued.await.unwrap(),
        40,
        "the baseline holds the commit mutex until its commit is acknowledged"
    );
    let mut accessor =
        Box::pin(
            accounting.reconcile_on_owned_task(&owner_tasks, &fence, &tracker, false, |_| {
                panic!("the baseline was enqueued twice")
            }),
        );
    assert!(futures::poll!(&mut accessor).is_pending());

    let recovery =
        accounting.reconcile_on_owned_task(&owner_tasks, &fence, &tracker, false, |_| {
            panic!("the baseline was enqueued twice")
        });
    baseline_done.send(Ok(())).unwrap();

    tokio::time::timeout(RECONCILIATION_TIMEOUT, recovery)
        .await
        .expect("recovery finishes while the earlier callers are not polled")
        .unwrap();
    accessor.await.unwrap();
    baseline.await.unwrap();
}

/// A reconciliation whose caller was dropped with its Store can enqueue its baseline later. The
/// next Store seals the old append fence before it commits the oplog and fixes its replay
/// horizon, so the seal must wait until that late baseline is committed.
#[test]
async fn sealing_the_append_fence_waits_for_a_reconciliation_whose_caller_was_dropped() {
    use tokio::sync::oneshot;

    let accounting = Arc::new(residency::MemoryAccounting::default());
    let owner_tasks = tasks::WorkerTasks::default();
    let fence = tasks::RuntimeAppendTasks::default();
    let tracker = accounting_tracker(80, 40);
    let (first_entered, first_enqueued) = oneshot::channel();
    let (first_done, first_receipt) = oneshot::channel();
    let mut first = Box::pin(accounting.reconcile_on_owned_task(
        &owner_tasks,
        &fence,
        &tracker,
        false,
        move |_| {
            first_entered.send(()).unwrap();
            first_receipt
        },
    ));
    assert!(futures::poll!(&mut first).is_pending());
    first_enqueued.await.unwrap();
    tracker.grow(3, Instant::now());
    let (reset_entered, reset_enqueued) = oneshot::channel();
    let (reset_done, reset_receipt) = oneshot::channel();
    let mut reset = Box::pin(accounting.reconcile_on_owned_task(
        &owner_tasks,
        &fence,
        &tracker,
        true,
        move |bytes| {
            reset_entered.send(bytes).unwrap();
            reset_receipt
        },
    ));
    assert!(futures::poll!(&mut reset).is_pending());
    drop(reset);

    let mut sealed = Box::pin(fence.seal_and_wait());
    assert!(futures::poll!(&mut sealed).is_pending());
    first_done.send(Ok(())).unwrap();

    assert_eq!(
        reset_enqueued.await.unwrap(),
        43,
        "the reset of a dropped caller still enqueues its baseline"
    );
    assert!(
        futures::poll!(&mut sealed).is_pending(),
        "the seal waits until the late baseline is committed"
    );
    reset_done.send(Ok(())).unwrap();
    tokio::time::timeout(RECONCILIATION_TIMEOUT, sealed)
        .await
        .expect("the seal ends once the late baseline is committed");
    assert!(
        matches!(
            accounting
                .reconcile_on_owned_task(&owner_tasks, &fence, &tracker, false, |_| panic!(
                    "a sealed fence admitted a reconciliation"
                ))
                .await,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::Restart
            })
        ),
        "a Store whose fence is sealed reconciles nothing"
    );
    first.await.unwrap();
}

/// A terminal entry of an interrupt that an archive layer did not store fails the waiters
/// with the cause. Only a fence is a lost shard, whose waiters are sent to the new owner.
#[test]
fn only_a_fenced_terminal_write_is_a_lost_shard() {
    let agent_id = AgentId::from_parts(7, 1);
    assert!(matches!(
        terminal_write_failure(OplogError::ArchiveWrite(crate::services::oplog::ArchiveWriteFailure {
            agent_id,
            level: 0,
            details: "injected archive failure".to_string(),
        })),
        Ok(WorkerExecutorError::OplogFailed { failure: OplogFailure::Failed { details }, .. })
            if details.contains("injected archive failure")
    ));
    let fence = OplogFence {
        agent_id,
        expected_epoch: ShardEpoch(1),
        actual_epoch: Some(ShardEpoch(2)),
    };
    assert_eq!(
        terminal_write_failure(OplogError::Fenced(fence.clone())),
        Err(fence)
    );
}

#[test]
fn an_ephemeral_agent_takes_no_snapshot_and_a_durable_agent_keeps_its_policy() {
    let policies = || {
        [
            SnapshotPolicy::EveryNInvocation { count: 1 },
            SnapshotPolicy::Periodic {
                period: Duration::from_secs(1),
            },
            SnapshotPolicy::Disabled,
        ]
    };
    let resolved =
        |mode| policies().map(|policy| format!("{:?}", snapshot_policy_of_mode(mode, policy)));

    assert_eq!(
        resolved(AgentMode::Durable),
        policies().map(|policy| format!("{policy:?}"))
    );
    assert_eq!(
        resolved(AgentMode::Ephemeral),
        [(); 3].map(|()| format!("{:?}", SnapshotPolicy::Disabled))
    );
}

/// The first reason that is not `Requested` is the lost shard; a requested retirement and a
/// later reason change nothing. The lost shard has one store, so every reader sees it.
#[test]
fn only_the_first_retirement_for_a_moved_shard_records_the_lost_shard() {
    let recorded = |lost: bool, reason: RetirementReason| {
        newly_lost(lost, &reason).map(|reason| format!("{reason:?}"))
    };

    assert_eq!(
        [
            recorded(false, RetirementReason::Requested),
            recorded(false, RetirementReason::ShardRevoked),
            recorded(false, RetirementReason::ShardNotAssigned),
            recorded(false, RetirementReason::Fenced(None)),
            recorded(true, RetirementReason::ShardRevoked),
            recorded(true, RetirementReason::Requested),
        ],
        [
            None,
            Some("ShardRevoked".to_string()),
            Some("ShardNotAssigned".to_string()),
            Some("Fenced(None)".to_string()),
            None,
            None,
        ]
    );
}

fn assisted_pending(
    source_revision: ComponentRevision,
    source_revision_start_index: OplogIndex,
    target_revision: ComponentRevision,
) -> PendingUpdateRef {
    PendingUpdateRef {
        timestamp: Timestamp::now_utc(),
        oplog_index: OplogIndex::from_u64(10),
        admission_index: OplogIndex::from_u64(10),
        target_revision,
        kind: PendingUpdateKind::SnapshotAssistedAutomatic(Box::new(AssistedSelection {
            source_revision_start_index,
            snapshot: UsableAutomaticSnapshot {
                index: OplogIndex::from_u64(7),
                component_revision: source_revision,
                filesystem_snapshot: None,
                bootstrap: None,
                kind: golem_common::model::RecordedSnapshotKind::Application,
            },
        })),
    }
}

#[test]
fn startup_charge_skips_rejected_assisted_targets() {
    let source_revision = ComponentRevision::new(2).unwrap();
    let source_revision_start_index = OplogIndex::from_u64(4);
    let rejected_target = ComponentRevision::new(3).unwrap();
    let next_target = ComponentRevision::new(4).unwrap();
    let mut status = AgentStatusRecord {
        component_revision: source_revision,
        component_revision_start_index: source_revision_start_index,
        ..Default::default()
    };
    status.pending_updates.push_back(assisted_pending(
        source_revision,
        source_revision_start_index.next(),
        rejected_target,
    ));

    assert_eq!(startup_component_charge_revision(&status), source_revision);

    status.pending_updates.push_back(PendingUpdateRef {
        timestamp: Timestamp::now_utc(),
        oplog_index: OplogIndex::from_u64(11),
        admission_index: OplogIndex::from_u64(11),
        target_revision: next_target,
        kind: PendingUpdateKind::Automatic,
    });
    assert_eq!(startup_component_charge_revision(&status), next_target);
}

/// A revert checks the target and the record of the head that a start instantiates only when
/// the strategy of the head is chosen: an automatic update still at its admission entry is
/// left to the start, also behind a snapshot-assisted head whose source does not hold.
#[test]
fn a_revert_checks_only_a_head_whose_strategy_is_chosen() {
    let source_revision = ComponentRevision::new(2).unwrap();
    let source_revision_start_index = OplogIndex::from_u64(4);
    let target = ComponentRevision::new(4).unwrap();
    let automatic = |oplog_index: u64, admission_index: u64| PendingUpdateRef {
        timestamp: Timestamp::now_utc(),
        oplog_index: OplogIndex::from_u64(oplog_index),
        admission_index: OplogIndex::from_u64(admission_index),
        target_revision: target,
        kind: PendingUpdateKind::Automatic,
    };
    let status_of = |updates: Vec<PendingUpdateRef>| AgentStatusRecord {
        component_revision: source_revision,
        component_revision_start_index: source_revision_start_index,
        pending_updates: updates.into_iter().collect(),
        ..Default::default()
    };
    let stale = assisted_pending(
        source_revision,
        source_revision_start_index.next(),
        ComponentRevision::new(3).unwrap(),
    );
    let checked =
        |status: &AgentStatusRecord| revert_checked_head(status).map(|update| update.oplog_index);

    assert_eq!(checked(&status_of(vec![automatic(11, 11)])), None);
    assert_eq!(
        checked(&status_of(vec![automatic(12, 11)])),
        Some(OplogIndex::from_u64(12))
    );
    assert_eq!(
        checked(&status_of(vec![stale.clone(), automatic(11, 11)])),
        None
    );
    assert_eq!(
        checked(&status_of(vec![stale, automatic(12, 11)])),
        Some(OplogIndex::from_u64(12))
    );
}

/// Admission and the epoch read are not atomic. An agent whose shard left the assignment in
/// between must be refused, not handed an oplog that asserts nothing.
#[test]
fn an_agent_whose_shard_left_the_assignment_is_refused_an_epoch() {
    let agent = AgentId::from_parts(7, 2);

    assert!(matches!(shard_epoch_to_assert(None, &agent), Ok(None)));
    assert!(matches!(
        shard_epoch_to_assert(
            Some(&ShardAssignment::unexpiring(1, [ShardId::new(0)])),
            &agent
        ),
        Ok(Some(ShardEpoch(0)))
    ));
    assert!(matches!(
        shard_epoch_to_assert(Some(&ShardAssignment::unexpiring(1, [])), &agent),
        Err(WorkerExecutorError::ShardingNotReady)
    ));
}

#[test]
fn a_kept_shard_supersedes_an_agent_only_when_its_epoch_rose() {
    assert!(epoch_superseded(Some(ShardEpoch(0)), Some(ShardEpoch(1))));
    assert!(!epoch_superseded(Some(ShardEpoch(1)), Some(ShardEpoch(1))));
    // An equal-revision redelivery carrying a lower epoch must not retire a newer handle.
    assert!(!epoch_superseded(Some(ShardEpoch(1)), Some(ShardEpoch(0))));
    assert!(!epoch_superseded(None, Some(ShardEpoch(1))));
    assert!(!epoch_superseded(Some(ShardEpoch(0)), None));
}

#[test]
fn a_delivery_gives_up_agents_off_its_shards_or_behind_their_shards_epoch() {
    let agent = AgentId::from_parts(7, 3);
    let at_epoch = |epoch: u64| ShardAssignment {
        shard_epochs: HashMap::from([(ShardId::new(0), ShardEpoch(epoch))]),
        ..ShardAssignment::unexpiring(1, [])
    };

    // Membership: no assignment, or one without the shard, gives the agent up whatever its
    // oplog asserts.
    for held in [None, Some(ShardEpoch(0))] {
        assert!(retired_by_assignment(None, &agent, held));
        assert!(retired_by_assignment(
            Some(&ShardAssignment::unexpiring(1, [])),
            &agent,
            held
        ));
    }

    // A kept shard gives the agent up only when its epoch rose past the one the oplog asserts.
    assert!(!retired_by_assignment(
        Some(&at_epoch(1)),
        &agent,
        Some(ShardEpoch(1))
    ));
    assert!(retired_by_assignment(
        Some(&at_epoch(1)),
        &agent,
        Some(ShardEpoch(0))
    ));
    assert!(!retired_by_assignment(
        Some(&at_epoch(0)),
        &agent,
        Some(ShardEpoch(1))
    ));
    // An agent asserting nothing, such as one still being created, is judged by membership.
    assert!(!retired_by_assignment(Some(&at_epoch(1)), &agent, None));
}

#[test]
fn scheduled_archive_remains_valid_after_the_oplog_advances() {
    let scheduled = OplogIndex::from_u64(10);
    assert!(scheduled_archive_is_current(scheduled, scheduled));
    assert!(scheduled_archive_is_current(
        OplogIndex::from_u64(11),
        scheduled
    ));
    assert!(!scheduled_archive_is_current(
        OplogIndex::from_u64(9),
        scheduled
    ));
}

#[test]
fn cancelled_resident_requests_are_pruned_without_dropping_snapshots() {
    let mut queue = resident_queue::ResidentQueue::default();
    let wait = queue.wait_for_residency();
    let (sender, wallet) = oneshot::channel();
    queue.push_back(QueuedWorkerInvocation::GetWalletCards { sender });
    queue.push_back(QueuedWorkerInvocation::SaveSnapshot);
    assert_eq!(queue.len(), 3);
    drop(wait);
    drop(wallet);
    queue.prune_abandoned();
    assert_eq!(queue.len(), 1);
    assert!(matches!(
        queue.pop_work(),
        Some(QueuedWorkerInvocation::SaveSnapshot)
    ));
}

#[test]
async fn residency_waits_receive_lifecycle_failures_and_survive_readiness_resolution() {
    let mut queue = resident_queue::ResidentQueue::default();
    let kept = queue.wait_for_residency();
    queue.resolve_readiness_awaiters(None);
    assert_eq!(queue.len(), 1);
    let error = WorkerExecutorError::runtime("initialization failed");
    queue.resolve_readiness_awaiters(Some(&error));
    assert!(queue.is_empty());
    assert!(matches!(kept.await.unwrap(), Err(actual) if actual == error));
}

#[test]
fn external_tool_deployment_revision_fence_is_optional_and_exact() {
    let listed = DeploymentRevision::try_from(7_u64).unwrap();
    let changed = DeploymentRevision::try_from(8_u64).unwrap();

    assert!(require_expected_tool_deployment_revision(None, changed).is_ok());
    assert!(require_expected_tool_deployment_revision(Some(listed), listed).is_ok());
    let error = require_expected_tool_deployment_revision(Some(listed), changed).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Invalid request: external tool deployment revision does not match"
    );
}

#[test]
fn recovery_acknowledgement_keeps_newer_cancellation_work_dirty() {
    let key = crate::durable_host::durable_stream::tests::identity().invocation;
    let mut cache = DurableTopologyRecoveryCache::default();
    let mut control = SessionControlMetadata::default();
    control.advance_coverage(OplogIndex::from_u64(12));
    cache.sessions.insert(key.clone(), control);
    cache.dirty.insert(key.clone());
    cache.acknowledge_recovery(&key, OplogIndex::from_u64(11));
    assert!(cache.dirty.contains(&key));
    cache.acknowledge_recovery(&key, OplogIndex::from_u64(12));
    assert!(!cache.dirty.contains(&key));
}

#[test]
async fn deletion_handles_retain_one_result_for_current_and_late_waiters() {
    let (handle, sender) = DeletionHandle::new();
    let first = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.wait().await })
    };
    tokio::task::yield_now().await;
    assert!(!first.is_finished());

    let error = WorkerExecutorError::runtime("injected deletion failure");
    sender.send(Err(error.clone())).unwrap();
    assert_eq!(first.await.unwrap(), Err(error.clone()));
    assert_eq!(handle.wait().await, Err(error));
}

#[test]
async fn deletion_sender_drop_completes_an_attempt_dropped_before_polling() {
    let (handle, sender) = DeletionHandle::new();
    drop(sender);

    let error = handle
        .wait()
        .await
        .expect_err("sender drop must publish failure");
    assert!(error.to_string().contains("terminal result"));
}

#[test]
fn recovery_error_classification_keeps_only_transient_failures_retryable() {
    assert!(matches!(
        recovery_agent_error(&WorkerExecutorError::runtime("temporary outage")),
        AgentError::Unknown(message) if message.contains("temporary outage")
    ));
    assert!(matches!(
        recovery_agent_error(&WorkerExecutorError::invalid_request("invalid export")),
        AgentError::InvalidRequest(message) if message == "invalid export"
    ));
    assert!(matches!(
        recovery_agent_error(&WorkerExecutorError::ComponentParseFailed {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::INITIAL,
            reason: "invalid wasm".to_string(),
        }),
        AgentError::InternalError(message) if message.contains("invalid wasm")
    ));
    let component_id = ComponentId::new();
    assert!(is_infrastructure_recovery_error(
        &WorkerExecutorError::ComponentNotFound { component_id }
    ));
    assert!(is_infrastructure_recovery_error(
        &WorkerExecutorError::recovery_required("payload backend unavailable")
    ));
    assert!(!is_infrastructure_recovery_error(
        &WorkerExecutorError::ComponentParseFailed {
            component_id,
            component_revision: ComponentRevision::INITIAL,
            reason: "invalid wasm".to_string(),
        }
    ));
}

#[test]
fn sandbox_creation_failures_require_host_recovery_and_keep_cleanup_failures() {
    use crate::filesystem::sandbox::FilesystemStorageError;
    use crate::services::agent_filesystem::CreateFailure;
    use std::io::{Error, ErrorKind};

    let errors = vec![
        Error::from(ErrorKind::PermissionDenied),
        Error::from(ErrorKind::ReadOnlyFilesystem),
        Error::from(ErrorKind::InvalidData),
        Error::from(ErrorKind::TimedOut),
    ];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let errors = errors
        .into_iter()
        .chain([libc::EIO, libc::ESTALE, libc::ENODEV].map(Error::from_raw_os_error));

    for error in errors {
        for cleanup_failed in [false, true] {
            let source = FilesystemStorageError::io(
                "create fresh runtime directory",
                None,
                error
                    .raw_os_error()
                    .map_or_else(|| Error::from(error.kind()), Error::from_raw_os_error),
            );
            let source = if cleanup_failed {
                source.during_cleanup()
            } else {
                source
            };
            let details = source.to_string();
            let CreateWorkerInstanceError::Failed {
                error,
                filesystem_cleanup_failure,
            } = CreateWorkerInstanceError::from(CreateFailure { source })
            else {
                panic!("sandbox creation failure must retain its error");
            };
            assert_eq!(error, WorkerExecutorError::recovery_required(details));
            assert!(is_infrastructure_recovery_error(&error));
            assert_eq!(filesystem_cleanup_failure.is_some(), cleanup_failed);
        }
    }
}

#[cfg(unix)]
#[test]
#[test_r::timeout("30s")]
async fn an_unwritable_sandbox_root_retries_creation_after_host_repair() {
    use crate::filesystem::sandbox::{SandboxFilesystemName, SandboxFilesystemProvisioning};
    use crate::services::agent_filesystem::CreateFailure;
    use crate::services::golem_config::FilesystemStorageMode;
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() == 0 } {
        return;
    }

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("sandboxes");
    std::fs::create_dir(&root).unwrap();
    let provisioning = SandboxFilesystemProvisioning::new(
        &FilesystemStorageMode::Directory {
            root: root.clone().into(),
        },
        golem_common::model::RetryConfig::default(),
    )
    .unwrap();
    let name = || {
        SandboxFilesystemName::new(
            "environment".to_string(),
            "component".to_string(),
            "agent".to_string(),
        )
        .unwrap()
    };
    let permissions = std::fs::metadata(&root).unwrap().permissions();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = provisioning.create_fresh(name()).await;
    std::fs::set_permissions(&root, permissions).unwrap();
    let source = match failed {
        Err(error) => error,
        Ok(_) => panic!("creation must fail on an unwritable root"),
    };
    assert_eq!(source.io_kind(), Some(std::io::ErrorKind::PermissionDenied));
    let details = source.to_string();
    let CreateWorkerInstanceError::Failed {
        error,
        filesystem_cleanup_failure,
    } = CreateWorkerInstanceError::from(CreateFailure { source })
    else {
        panic!("sandbox creation failure must retain its error");
    };
    assert_eq!(error, WorkerExecutorError::recovery_required(details));
    assert!(is_infrastructure_recovery_error(&error));
    assert!(filesystem_cleanup_failure.is_none());
    let filesystem = provisioning.create_fresh(name()).await.unwrap();
    <SandboxFilesystem as SandboxFilesystemAdapter>::delete_and_verify(filesystem)
        .await
        .unwrap();
}

#[test]
fn recovery_error_classification_unwraps_failed_resume() {
    let error = WorkerExecutorError::failed_to_resume_worker(
        AgentId::from_parts(7, 4),
        WorkerExecutorError::InvocationFailed {
            error: AgentError::TransientError("retry me".to_string()),
            stderr: String::new(),
        },
    );

    assert_eq!(
        recovery_agent_error(&error),
        AgentError::TransientError("retry me".to_string())
    );
}

#[test]
fn recovery_error_classification_preserves_read_only_violation() {
    assert!(matches!(
        recovery_agent_error(&WorkerExecutorError::ReadOnlyViolation {
            method: "get-state".to_string(),
            host_function: "filesystem.write".to_string(),
        }),
        AgentError::ReadOnlyViolation(_)
    ));
}

/// A lost shard is neither recorded nor retried in place, whichever path it failed: a recovery
/// `Error` entry, like an in-place retry of a streaming-session completion, would write to or
/// reopen an oplog whose owner has changed. Every path classifies with the same predicate, so
/// the shapes one of them recognises are recognised by all.
#[test]
fn a_failure_that_is_a_lost_shard_is_given_up_on_every_path() {
    let agent_id = AgentId::from_parts(7, 5);
    let fence = OplogFence {
        agent_id,
        expected_epoch: ShardEpoch(2),
        actual_epoch: Some(ShardEpoch(3)),
    };

    // A text failure is never a fence: only the typed refusal is.
    assert!(
        RetirementReason::of_error(&WorkerExecutorError::runtime(
            OplogError::Fenced(fence.clone()).to_string()
        ))
        .is_none()
    );
    // The typed refusal keeps its epochs.
    assert!(matches!(
        RetirementReason::of_error(&WorkerExecutorError::oplog_fenced(agent_id, 2, Some(3))),
        Some(RetirementReason::Fenced(Some(carried))) if carried == fence
    ));
    // Without a latched fence: a shard revoked or reassigned interrupts the agent with
    // `ShardLost` and writes nothing, so no fence ever latches.
    assert!(matches!(
        RetirementReason::of_error(&WorkerExecutorError::Interrupted {
            kind: InterruptKind::ShardLost
        }),
        Some(RetirementReason::Fenced(None))
    ));

    // Every other failure is still the agent's own, to be recorded or retried.
    for kind in [
        InterruptKind::Interrupt(Timestamp::now_utc()),
        InterruptKind::Suspend(Timestamp::now_utc()),
        InterruptKind::Restart,
        InterruptKind::Jump,
    ] {
        assert!(
            RetirementReason::of_error(&WorkerExecutorError::Interrupted { kind }).is_none(),
            "{kind:?} is not a lost shard"
        );
    }
    assert!(RetirementReason::of_error(&WorkerExecutorError::runtime("boom")).is_none());
}

#[test]
fn pending_manual_update_keeps_storage_key_but_has_no_semantic_key() {
    let target_revision = ComponentRevision::new(2).unwrap();
    let (semantic_key, storage_key, payload, _, _) =
        into_pending_invocation_parts(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
        });

    assert!(semantic_key.is_none());
    assert!(!storage_key.0.is_nil());
    assert!(matches!(
        payload,
        AgentInvocationPayload::ManualUpdate {
            target_revision: actual,
            ..
        } if actual == target_revision
    ));
}

#[test]
fn rejected_automatic_snapshot_uses_manual_replay_revision() {
    let active_revision = ComponentRevision::new(3).unwrap();
    let replay_revision = ComponentRevision::new(2).unwrap();
    let snapshot_index = OplogIndex::from_u64(10);
    let status = AgentStatusRecord {
        component_revision: active_revision,
        component_revision_for_replay: replay_revision,
        last_automatic_snapshot: Some(golem_common::model::AutomaticSnapshot {
            index: snapshot_index,
            timestamp: Timestamp::from(1_000),
            component_revision: active_revision,
            files: golem_common::model::SnapshotFiles::Unnamed,
            bootstrap: None,
            kind: golem_common::model::RecordedSnapshotKind::Application,
        }),
        ..Default::default()
    };

    let rejecting = |index| SnapshotExclusions::default().rejecting(index, &status);
    let rejected = rejecting(snapshot_index);
    let other = rejecting(OplogIndex::from_u64(9));
    assert_eq!(
        StartSelection::of(&status, &rejected, false).replay_revision,
        replay_revision
    );
    assert_eq!(
        StartSelection::of(&status, &other, false).replay_revision,
        active_revision
    );
}

#[test]
fn active_filesystem_effects_exclude_an_otherwise_idle_worker() {
    assert!(running_worker_can_be_evicted(
        true, false, false, false, false
    ));
    assert!(!running_worker_can_be_evicted(
        true, false, false, true, false
    ));
    assert!(!running_worker_can_be_evicted(
        true, false, false, false, true
    ));
}

#[test]
async fn cache_retirement_guard_rolls_back_and_wakes_parked_recovery() {
    let in_progress = AtomicBool::new(true);
    let changed = tokio::sync::Notify::new();
    let mut notification = std::pin::pin!(changed.notified());
    notification.as_mut().enable();
    {
        let _retirement = WorkerCacheRetirement {
            in_progress: &in_progress,
            changed: &changed,
            committed: false,
        };
    }
    assert!(!in_progress.load(Ordering::Acquire));
    assert!(futures::poll!(notification.as_mut()).is_ready());

    in_progress.store(true, Ordering::Release);
    let mut notification = std::pin::pin!(changed.notified());
    notification.as_mut().enable();
    WorkerCacheRetirement {
        in_progress: &in_progress,
        changed: &changed,
        committed: false,
    }
    .commit();
    assert!(in_progress.load(Ordering::Acquire));
    assert!(futures::poll!(notification.as_mut()).is_ready());
}

#[test]
fn merging_unloaded_states_preserves_startup_failure() {
    let state = merge_final_worker_state(
        FinalWorkerState::Unloaded {
            startup_failure: None,
        },
        FinalWorkerState::Unloaded {
            startup_failure: Some(WorkerExecutorError::runtime("startup failed")),
        },
    );

    assert!(matches!(
        state,
        FinalWorkerState::Unloaded {
            startup_failure: Some(_)
        }
    ));
}

#[test]
fn inactivity_outranks_unloaded_states_in_both_orders() {
    let inactive = || FinalWorkerState::Inactive(WorkerExecutorError::runtime("inactive"));
    for unloaded in [None, Some(WorkerExecutorError::runtime("startup failed"))] {
        let unloaded = || FinalWorkerState::Unloaded {
            startup_failure: unloaded.clone(),
        };
        for (current, requested) in [(inactive(), unloaded()), (unloaded(), inactive())] {
            assert!(matches!(
                merge_final_worker_state(current, requested),
                FinalWorkerState::Inactive(error) if error.to_string().contains("inactive")
            ));
        }
    }
}

#[test]
fn concurrent_startup_callers_share_one_attempt() {
    let tracker = Arc::new(StartupAttemptTracker::default());
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let handles = (0..16)
        .map(|_| {
            let tracker = tracker.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                tracker.begin(None)
            })
        })
        .collect::<Vec<_>>();

    let attempts = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    assert!(attempts.iter().all(|attempt| *attempt == attempts[0]));
    assert_eq!(tracker.pending(), Some(attempts[0]));
}

#[test]
fn oom_retry_preserves_startup_attempt() {
    let tracker = StartupAttemptTracker::default();
    let initial = tracker.begin(None);

    let retry = tracker.begin(Some(initial));

    assert_eq!(retry, initial);
    assert_eq!(tracker.current().unwrap(), Some(initial));
    assert!(!tracker.complete(Uuid::new_v4(), &Ok(())));
    assert_eq!(tracker.pending(), Some(initial));
    assert!(tracker.complete(initial, &Ok(())));
    assert_eq!(tracker.current().unwrap(), None);
}

#[test]
fn stale_startup_completion_keeps_failure_until_next_attempt() {
    let tracker = StartupAttemptTracker::default();
    let failed = tracker.begin(None);
    let error = WorkerExecutorError::runtime("startup failed");

    assert!(tracker.complete(failed, &Err(error.clone())));
    assert_eq!(tracker.pending(), None);
    assert_eq!(tracker.current().unwrap_err(), error);
    assert!(!tracker.complete(failed, &Ok(())));
    assert_eq!(tracker.current().unwrap_err(), error);

    let next = tracker.begin(None);
    assert_ne!(next, failed);
    assert_eq!(tracker.current().unwrap(), Some(next));
}

#[test]
fn startup_success_requires_matching_active_attempt() {
    let tracker = StartupAttemptTracker::default();
    let attempt = tracker.begin(None);

    assert!(!tracker.complete_success_if_active(attempt, None));
    assert_eq!(tracker.pending(), Some(attempt));
    assert!(!tracker.complete_success_if_active(attempt, Some(Uuid::new_v4())));
    assert_eq!(tracker.pending(), Some(attempt));
    assert!(tracker.complete_success_if_active(attempt, Some(attempt)));
    assert_eq!(tracker.current().unwrap(), None);
}

#[test]
fn stop_wins_atomic_startup_completion() {
    let tracker = Arc::new(StartupAttemptTracker::default());
    let attempt = tracker.begin(None);
    let active_attempt = Arc::new(StdMutex::new(Some(attempt)));
    let (stop_holds_instance, wait_for_stop) = std::sync::mpsc::channel();
    let (allow_stop_to_finish, finish_stop) = std::sync::mpsc::channel();

    let stop = {
        let active_attempt = active_attempt.clone();
        std::thread::spawn(move || {
            let mut active_attempt = active_attempt.lock().unwrap();
            *active_attempt = None;
            stop_holds_instance.send(()).unwrap();
            finish_stop.recv().unwrap();
        })
    };

    wait_for_stop.recv().unwrap();
    let (completion_started, wait_for_completion) = std::sync::mpsc::channel();
    let completion = {
        let tracker = tracker.clone();
        let active_attempt = active_attempt.clone();
        std::thread::spawn(move || {
            completion_started.send(()).unwrap();
            let active_attempt = *active_attempt.lock().unwrap();
            assert!(!tracker.complete_success_if_active(attempt, active_attempt));
            let error = WorkerExecutorError::unknown("Worker stopped before startup completed");
            assert!(tracker.complete(attempt, &Err(error.clone())));
            tracker.current()
        })
    };

    wait_for_completion.recv().unwrap();
    allow_stop_to_finish.send(()).unwrap();
    stop.join().unwrap();
    let error = WorkerExecutorError::unknown("Worker stopped before startup completed");
    assert!(
        matches!(completion.join().unwrap(), Err(actual) if actual.to_string() == error.to_string())
    );
}

#[test]
async fn stopping_durable_stream_reconciler_waits_for_in_flight_pass() {
    let reconciler = Arc::new(DurableStreamAttachmentReconciler::new(
        CancellationToken::new(),
    ));
    let shutdown = reconciler.shutdown.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        started_tx.send(()).unwrap();
        finish_rx.await.unwrap();
        completed_tx.send(()).unwrap();
        shutdown.cancelled().await;
    });
    reconciler.start(handle);
    started_rx.await.unwrap();

    let mut stopping = tokio::spawn({
        let reconciler = reconciler.clone();
        async move { reconciler.stop().await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut stopping)
            .await
            .is_err(),
        "stop returned before the in-flight pass completed"
    );
    finish_tx.send(()).unwrap();

    completed_rx
        .await
        .expect("in-flight reconciliation pass did not complete");
    tokio::time::timeout(Duration::from_secs(1), stopping)
        .await
        .expect("stop did not return after the in-flight pass completed")
        .expect("stop task failed");
    assert!(reconciler.handle.lock().await.is_none());
}

#[test]
async fn cancelled_reconciler_stop_retains_the_in_flight_pass_barrier() {
    let reconciler = Arc::new(DurableStreamAttachmentReconciler::new(
        CancellationToken::new(),
    ));
    let shutdown = reconciler.shutdown.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        started_tx.send(()).unwrap();
        finish_rx.await.unwrap();
        shutdown.cancelled().await;
    });
    reconciler.start(handle);
    started_rx.await.unwrap();

    let first_stop = tokio::spawn({
        let reconciler = reconciler.clone();
        async move { reconciler.stop().await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if reconciler.handle.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first stop did not acquire the handle barrier");
    first_stop.abort();
    first_stop.await.expect_err("first stop was not cancelled");

    let mut second_stop = tokio::spawn({
        let reconciler = reconciler.clone();
        async move { reconciler.stop().await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut second_stop)
            .await
            .is_err(),
        "retrying stop lost the in-flight pass barrier"
    );
    finish_tx.send(()).unwrap();

    tokio::time::timeout(Duration::from_secs(1), second_stop)
        .await
        .expect("retrying stop did not return after the in-flight pass completed")
        .expect("retrying stop task failed");
    assert!(reconciler.handle.lock().await.is_none());
}

#[test]
async fn quiescent_durable_stream_maintenance_waits_for_committed_state_change() {
    let shutdown = CancellationToken::new();
    let changed = tokio::sync::Notify::new();
    let notification = changed.notified();
    tokio::pin!(notification);
    notification.as_mut().enable();
    let mut waiting = Box::pin(wait_for_durable_stream_maintenance(
        &shutdown,
        notification,
        None,
    ));

    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut waiting)
            .await
            .is_err(),
        "quiescent maintenance woke without a committed stream-state change"
    );
    changed.notify_waiters();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("maintenance did not observe committed stream-state change")
    );
}

#[test]
async fn failed_durable_stream_maintenance_keeps_its_retry_deadline() {
    let shutdown = CancellationToken::new();

    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_durable_stream_maintenance(
                &shutdown,
                std::future::pending(),
                Some(Duration::from_millis(10)),
            ),
        )
        .await
        .expect("failed maintenance did not wake at its retry deadline")
    );
}

#[test]
async fn durable_stream_maintenance_retains_changes_during_a_pass_and_stops_when_parked() {
    let shutdown = CancellationToken::new();
    let changed = tokio::sync::Notify::new();
    let notification = changed.notified();
    tokio::pin!(notification);
    notification.as_mut().enable();
    changed.notify_waiters();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_durable_stream_maintenance(&shutdown, notification, None),
        )
        .await
        .expect("a change during maintenance was lost before parking")
    );

    let mut parked = Box::pin(wait_for_durable_stream_maintenance(
        &shutdown,
        changed.notified(),
        None,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut parked)
            .await
            .is_err(),
        "a consumed notification must not keep maintenance running"
    );
    shutdown.cancel();
    assert!(
        !tokio::time::timeout(Duration::from_secs(1), parked)
            .await
            .expect("shutdown did not wake parked maintenance")
    );
}

#[test]
fn allocated_memory_sums_unique_untouched_backings() -> anyhow::Result<()> {
    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(
        &engine,
        r#"(module
                (memory $aliased 2 3)
                (export "a" (memory $aliased))
                (export "b" (memory $aliased))
                (memory 4 5)
            )"#,
    )?;
    let mut store = Store::new(&engine, ());
    wasmtime::Instance::new(&mut store, &module, &[])?;

    assert_eq!(instance::allocated_memory_bytes(&store), Ok(6 * 65_536));
    Ok(())
}

#[test]
fn allocated_memory_includes_the_gc_heap_allocated_during_instantiation() -> anyhow::Result<()> {
    let engine = wasmtime::Engine::new(
        &golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache(),
    )?;
    let module = wasmtime::Module::new(
        &engine,
        r#"(module
                (type $arr (array (mut i32)))
                (global $keep (mut (ref null $arr)) (ref.null $arr))
                (memory 1)
                (func $init (global.set $keep (array.new_default $arr (i32.const 1024))))
                (start $init)
            )"#,
    )?;
    let mut store = Store::new(&engine, ());
    store.set_fuel(u64::MAX)?;
    store.set_epoch_deadline(u64::MAX);
    wasmtime::Instance::new(&mut store, &module, &[])?;

    let gc_heap = store.gc_heap_capacity() as u64;
    assert!(gc_heap > 0, "the start function must allocate a GC heap");
    assert_eq!(
        instance::allocated_memory_bytes(&store),
        Ok(65_536 + gc_heap)
    );
    Ok(())
}

#[test]
fn reconstructed_ephemeral_agent_is_terminal() {
    let instance = WorkerInstance::Inactive(inactive_ephemeral_agent_error());

    assert!(matches!(
        instance.startup_failure(),
        Some(WorkerExecutorError::InvalidRequest { details })
            if details == "An ephemeral agent cannot accept another invocation or be resumed"
    ));
}

#[test]
fn filesystem_cleanup_failure_overrides_pending_unload() {
    let cleanup_error = WorkerExecutorError::runtime("cleanup failed");
    let final_state = merge_final_worker_state(
        FinalWorkerState::Unloaded {
            startup_failure: None,
        },
        FinalWorkerState::CleanupFailed(cleanup_error),
    );

    assert!(matches!(final_state, FinalWorkerState::CleanupFailed(_)));
}

#[test]
fn filesystem_cleanup_failure_prevents_successful_deletion() {
    let final_state = merge_final_worker_state(
        FinalWorkerState::Deleting,
        FinalWorkerState::CleanupFailed(WorkerExecutorError::runtime("cleanup failed")),
    );

    assert!(matches!(final_state, FinalWorkerState::CleanupFailed(_)));
}

#[test]
async fn panicked_run_loop_join_becomes_cleanup_failure_and_notifies_stopper() {
    let run_loop = tokio::spawn(async { panic!("injected run-loop panic") });
    let error = run_loop.await.expect_err("run loop must panic");
    let error = WorkerExecutorError::runtime(format!(
        "invocation loop task stopped unexpectedly: {error}"
    ));
    let notify = OneShotEvent::new();
    let waiter = notify.clone();
    let mut instance = WorkerInstance::Stopping(StoppingWorker {
        notify: notify.clone(),
        final_state: FinalWorkerState::Unloaded {
            startup_failure: None,
        },
        pending_live_invocations: PendingLiveInvocationDisposition::Preserve,
    });

    merge_run_loop_failure(&mut instance, error);
    notify.set();

    tokio::time::timeout(Duration::from_secs(1), waiter.wait())
        .await
        .expect("stop notification must not be stranded");
    assert!(matches!(
        instance,
        WorkerInstance::Stopping(StoppingWorker {
            final_state: FinalWorkerState::CleanupFailed(_),
            ..
        })
    ));
}

#[test]
fn no_store_restart_acknowledges_receipt_and_clears_latched_interrupt() {
    let mut status = ExecutionStatus::loading(AgentMode::Durable);
    let receipt = Arc::new(tokio::sync::broadcast::channel(1).0);
    let mut observer = receipt.subscribe();
    assert!(status.publish_interrupt(InterruptKind::Restart, receipt, None));

    acknowledge_no_store_interruption(&mut status, Some(InterruptKind::Restart));

    assert!(matches!(status, ExecutionStatus::Suspended { .. }));
    assert_eq!(observer.try_recv(), Ok(()));
}

#[test]
fn no_store_acknowledgement_preserves_a_different_published_kind() {
    let mut status = ExecutionStatus::loading(AgentMode::Durable);
    let receipt = Arc::new(tokio::sync::broadcast::channel(1).0);
    let mut observer = receipt.subscribe();
    let kind = InterruptKind::Interrupt(Timestamp::now_utc());
    assert!(status.publish_interrupt(kind, receipt, None));

    acknowledge_no_store_interruption(&mut status, Some(InterruptKind::Restart));

    assert!(
        matches!(status, ExecutionStatus::Interrupting { interrupt_kind, .. } if interrupt_kind == kind)
    );
    assert_eq!(
        observer.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    );
}

#[test]
fn post_join_runtime_retains_cleanup_health_before_stopping_completion() {
    let error = WorkerExecutorError::runtime("actor loss cleanup");
    let mut runtime = WorkerInstance::Stopping(StoppingWorker {
        notify: OneShotEvent::new(),
        final_state: FinalWorkerState::Deleting,
        pending_live_invocations: PendingLiveInvocationDisposition::Fail,
    });
    assert!(runtime.retained_cleanup_failure().is_none());

    merge_run_loop_failure(&mut runtime, error.clone());
    assert_eq!(runtime.retained_cleanup_failure(), Some(&error));
    runtime = WorkerInstance::CleanupFailed(error.clone());
    assert_eq!(runtime.retained_cleanup_failure(), Some(&error));
}

#[test]
fn ephemeral_agent_accepts_only_one_invocation_identity() {
    let first = InvocationId(Uuid::new_v4());
    let second = InvocationId(Uuid::new_v4());
    let mut state = EphemeralInvocationState::Available;

    assert!(state.accept(&first).is_ok());
    assert!(state.accept(&first).is_ok());
    assert!(state.accept(&second).is_err());

    let mut reconstructed = EphemeralInvocationState::Accepted(None);
    assert!(reconstructed.accept(&first).is_err());
}

#[test]
fn hydrated_invocation_result_cache_is_bounded() {
    let first = InvocationId(Uuid::from_u128(1));
    let second = InvocationId(Uuid::from_u128(2));
    let mut cache = HydratedInvocationResultCache::new(1);
    cache.insert(
        first,
        InvocationResult::Lazy {
            stderr: Default::default(),
            oplog_idx: OplogIndex::from_u64(2),
            background_failure: None,
        },
        0,
        OplogIndex::from_u64(2),
    );

    cache.insert(
        second,
        InvocationResult::Lazy {
            stderr: Default::default(),
            oplog_idx: OplogIndex::from_u64(4),
            background_failure: None,
        },
        0,
        OplogIndex::from_u64(4),
    );

    assert!(!cache.contains_key(&first));
    assert!(cache.contains_key(&second));
}

#[test]
fn hydrated_invocation_results_share_payloads_but_reject_deleted_branches() {
    let key = InvocationId(Uuid::from_u128(3));
    let index = OplogIndex::from_u64(4);
    let status = AgentStatusRecord::default();
    let generation = status.invocation_results.revert_generation();
    let result = Arc::new(InvocationResult::Cached {
        result: Ok(AgentInvocationOutput {
            result: AgentInvocationResult::AgentMethod {
                output: SchemaValue::List {
                    elements: (0..10_000)
                        .map(|i| SchemaValue::U8((i % 251) as u8))
                        .collect(),
                },
            },
            consumed_fuel: Some(123),
            invocation_status: None,
            component_revision: Some(ComponentRevision::INITIAL),
            agent_id: None,
            idempotency_key: Some(key),
            oplog_index: Some(index),
            agent_fingerprint: None,
            background_failure: None,
        }),
    });
    let mut cache = HydratedInvocationResultCache::new(1);
    cache.insert(key, result.clone(), generation, index);
    let (first, found_index) = cache.get_valid(&key, &status).unwrap();
    assert_eq!(found_index, index);
    assert!(Arc::ptr_eq(first, &result));
    let follower = first.clone();
    cache.insert(key, follower.clone(), generation, index);
    assert!(Arc::ptr_eq(
        cache.get_valid(&key, &status).unwrap().0,
        &follower
    ));

    cache.insert(key, result.clone(), generation + 1, index);
    assert!(cache.get_valid(&key, &status).is_none());
    cache.remove(&key);
    assert!(cache.get_valid(&key, &status).is_none());
    match lookup_result_from_cached_result(&status, &key, Arc::unwrap_or_clone(follower)) {
        LookupResult::Complete(Ok(output)) => {
            assert_eq!(output.consumed_fuel, Some(123));
            assert_eq!(output.oplog_index, Some(index));
            let AgentInvocationResult::AgentMethod { output } = output.result else {
                panic!("expected method result");
            };
            let SchemaValue::List { elements } = output else {
                panic!("expected list output");
            };
            assert_eq!(elements.len(), 10_000);
            assert_eq!(elements[9_999], SchemaValue::U8(210));
        }
        other => panic!("expected completed result, got {other:?}"),
    }
}

#[test]
fn ephemeral_invocation_rejects_a_key_even_when_it_may_exist() {
    let environment_id = golem_common::base_model::environment::EnvironmentId(Uuid::from_u128(1));
    let result = validate_resolved_invocation_identity(
        AgentMode::Ephemeral,
        environment_id,
        &AgentId::from_parts(7, 1),
        true,
        &IdempotencyKey::new("raw-ephemeral-owner-key".to_string()),
        InvocationFreshnessDisposition::MayExist,
    );

    assert!(matches!(
        result,
        Err(WorkerExecutorError::InvalidRequest { details })
            if details == "An ephemeral agent has no key: address it by ID"
    ));
}

#[test]
fn known_fresh_ephemeral_invocation_requires_key_derived_agent_id() {
    let environment_id = golem_common::base_model::environment::EnvironmentId(Uuid::from_u128(1));
    let type_id = golem_common::model::type_id::TypeId::try_from(7u32).unwrap();
    let idempotency_key = IdempotencyKey::new("raw-ephemeral-owner-key".to_string());
    let expected_agent_id =
        AgentId::ephemeral_invocation(environment_id, type_id, &idempotency_key);

    assert!(
        validate_resolved_invocation_identity(
            AgentMode::Ephemeral,
            environment_id,
            &expected_agent_id,
            false,
            &idempotency_key,
            InvocationFreshnessDisposition::KnownFresh,
        )
        .is_ok()
    );
    assert!(
        validate_resolved_invocation_identity(
            AgentMode::Ephemeral,
            environment_id,
            &AgentId::from_parts(7, 1),
            false,
            &idempotency_key,
            InvocationFreshnessDisposition::KnownFresh,
        )
        .is_err()
    );
}

#[test]
fn durable_may_exist_invocation_identity_is_unchanged() {
    assert!(
        validate_resolved_invocation_identity(
            AgentMode::Durable,
            golem_common::base_model::environment::EnvironmentId(Uuid::from_u128(1)),
            &AgentId::from_parts(7, 1),
            true,
            &IdempotencyKey::new("raw-durable-owner-key".to_string()),
            InvocationFreshnessDisposition::MayExist,
        )
        .is_ok()
    );
}

#[test]
fn start_attempt_exact_duplicate_matches_and_mismatch_does_not() {
    use golem_common::model::durable_stream::{DurableStreamHandle, StreamId};

    let environment_id = golem_common::base_model::environment::EnvironmentId(Uuid::from_u128(1));
    let agent_id = AgentId::from_parts(7, 6);
    let fingerprint = AgentFingerprint(Uuid::from_u128(3));
    let session_key = golem_common::base_model::durable_stream::StreamInvocationId {
        callee_environment_id: environment_id,
        callee: agent_id,
        callee_fingerprint: fingerprint,
        idempotency_key: InvocationId(Uuid::from_u128(4)),
    };
    let attempt = StartAttemptDescriptor {
        format_version: DURABLE_STREAM_FORMAT_VERSION,
        session_key: session_key.clone(),
        attachment_id: golem_common::base_model::durable_stream::AttachmentId::primary(
            environment_id,
            &agent_id,
            &session_key.idempotency_key,
        )
        .unwrap(),
        expected_callee_fingerprint: fingerprint,
        attempt_id: golem_common::base_model::durable_stream::AttemptId::fresh(),
        invocation: PersistedStreamInvocationDescriptor {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key,
            target_component_revision: ComponentRevision::INITIAL,
            target:
                golem_common::base_model::durable_stream::PersistedInvocationTarget::AgentMethod {
                    method_name: "consume".to_string(),
                },
            invocation_value: vec![1],
            stream_handles: Vec::new(),
            execution_config: vec![2],
            effective_identity: vec![3],
        },
        effective_identity: vec![3],
        live_join_buffer_events: 8,
    };

    assert!(stream_attempt_matches(&attempt, &attempt.clone()));

    let mut mismatched = attempt.clone();
    mismatched.live_join_buffer_events += 1;
    assert!(!stream_attempt_matches(&attempt, &mismatched));

    let mut mismatched = attempt.clone();
    mismatched.invocation.target =
        golem_common::base_model::durable_stream::PersistedInvocationTarget::AgentMethod {
            method_name: "other".to_string(),
        };
    assert!(!stream_attempt_matches(&attempt, &mismatched));

    let mut mismatched = attempt.clone();
    mismatched.attempt_id = golem_common::base_model::durable_stream::AttemptId::fresh();
    assert!(!stream_attempt_matches(&attempt, &mismatched));

    let mut retried = attempt.clone();
    retried.attempt_id = golem_common::base_model::durable_stream::AttemptId::fresh();
    retried.attachment_id = golem_common::base_model::durable_stream::AttachmentId(Uuid::new_v4());
    retried.live_join_buffer_events += 1;
    retried.invocation.execution_config = vec![9];
    assert!(stream_slot_session_matches(&attempt, &retried));

    retried.invocation.invocation_value = vec![4];
    assert!(!stream_slot_session_matches(&attempt, &retried));

    let mut retried = attempt.clone();
    retried.effective_identity = vec![8];
    assert!(!stream_slot_session_matches(&attempt, &retried));

    let mut persisted = attempt.clone();
    persisted
        .invocation
        .stream_handles
        .push(DurableStreamHandle {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            stream_id: StreamId::derive(
                environment_id,
                &agent_id,
                fingerprint,
                OplogIndex::INITIAL,
            ),
            producer_environment_id: environment_id,
            producer: agent_id,
            expected_producer_fingerprint: fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: attempt.session_key.clone(),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([17; 32]),
        });
    let mut reissued = persisted.clone();
    reissued.invocation.stream_handles[0].producer_generation = OplogIndex::from_u64(19);
    assert!(stream_attempt_matches(&persisted, &reissued));
    assert!(stream_slot_session_matches(&persisted, &reissued));
}

fn status_with_current_key(status: AgentStatus, key: &InvocationId) -> AgentStatusRecord {
    let mut record = AgentStatusRecord {
        status,
        ..AgentStatusRecord::default()
    };
    record.running.start(
        *key,
        golem_common::model::InvocationRequestRef {
            index: OplogIndex::INITIAL,
            accepted_at: Timestamp::from(0),
            operation: None,
            creation_record: None,
        },
        Timestamp::from(0),
    );
    record
}

#[test]
fn lookup_keeps_retrying_error_pending() {
    let key = InvocationId(Uuid::new_v4());
    let lookup = lookup_result_from_cached_result(
        &status_with_current_key(AgentStatus::Retrying, &key),
        &key,
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Trap {
                trap_type: TrapType::Error {
                    error: AgentError::TransientError("in-function retry".to_string()),
                    retry_from: OplogIndex::from_u64(17),
                    semantic_trap_retry_override: None,
                    provenance: crate::model::FailureProvenance::Host,
                },
                stderr: String::new(),
            }),
        },
    );

    assert!(matches!(lookup, LookupResult::Pending));
}

#[test]
fn lookup_reports_method_failure_even_before_status_projection() {
    let key = InvocationId(Uuid::new_v4());
    let error = AgentError::InternalError("method gave up".into());
    for status in [
        AgentStatus::Running,
        AgentStatus::Idle,
        AgentStatus::Retrying,
    ] {
        let lookup = lookup_result_from_cached_result(
            &status_with_current_key(status, &key),
            &key,
            InvocationResult::Cached {
                result: Err(FailedInvocationResult::Method {
                    error: error.clone(),
                    stderr: "method stderr".into(),
                }),
            },
        );
        match lookup {
            LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed {
                error: actual,
                stderr,
            })) => {
                assert_eq!(actual, error);
                assert_eq!(stderr, "method stderr");
            }
            other => panic!("expected method failure, got {other:?}"),
        }
    }
}

#[test]
fn lookup_reports_terminal_error_as_failure() {
    let key = InvocationId(Uuid::new_v4());
    let lookup = lookup_result_from_cached_result(
        &status_with_current_key(AgentStatus::Failed, &key),
        &key,
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Trap {
                trap_type: TrapType::Error {
                    error: AgentError::TransientError("in-function retry".to_string()),
                    retry_from: OplogIndex::from_u64(17),
                    semantic_trap_retry_override: None,
                    provenance: crate::model::FailureProvenance::Host,
                },
                stderr: String::new(),
            }),
        },
    );

    match lookup {
        LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed {
            error: AgentError::TransientError(details),
            stderr,
        })) => {
            assert_eq!(details, "in-function retry");
            assert!(stderr.is_empty());
        }
        other => panic!("expected terminal lookup failure, got {other:?}"),
    }
}

#[test]
fn lookup_keeps_prior_retry_error_pending_during_recovery_failure() {
    let key = InvocationId(Uuid::new_v4());
    let mut status = status_with_current_key(AgentStatus::Failed, &key);
    status.last_error_kind = Some(OplogErrorKind::Recovery);
    let lookup = lookup_result_from_cached_result(
        &status,
        &key,
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Trap {
                trap_type: TrapType::Error {
                    error: AgentError::TransientError("prior retry".to_string()),
                    retry_from: OplogIndex::from_u64(17),
                    semantic_trap_retry_override: None,
                    provenance: crate::model::FailureProvenance::Host,
                },
                stderr: String::new(),
            }),
        },
    );

    assert!(matches!(lookup, LookupResult::Pending));
}

#[test]
fn reconstructed_permission_denial_keeps_its_executor_error_type() {
    let key = InvocationId(Uuid::new_v4());
    let lookup = lookup_result_from_cached_result(
        &AgentStatusRecord::default(),
        &key,
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Trap {
                trap_type: TrapType::Error {
                    error: AgentError::PermissionDenied("permission denied".to_string()),
                    retry_from: OplogIndex::from_u64(17),
                    semantic_trap_retry_override: None,
                    provenance: crate::model::FailureProvenance::Host,
                },
                stderr: String::new(),
            }),
        },
    );

    assert!(matches!(
        lookup,
        LookupResult::Complete(Err(WorkerExecutorError::PermissionDenied { details }))
            if details == "permission denied"
    ));
}

#[test]
fn cancelled_result_is_a_typed_cancellation_and_not_an_invalid_request() {
    let key = InvocationId(Uuid::new_v4());
    let lookup = lookup_result_from_cached_result(
        &AgentStatusRecord::default(),
        &key,
        InvocationResult::Cancelled,
    );

    assert!(matches!(
        lookup,
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    ));
}

#[test]
fn invocation_rejection_fails_only_the_rejected_pending_key() {
    let rejected = InvocationId(Uuid::new_v4());
    let still_pending = InvocationId(Uuid::new_v4());
    let status = AgentStatusRecord {
        pending_invocations: vec![PendingInvocationRef {
            ancestors_here: Default::default(),
            timestamp: Timestamp::now_utc(),
            not_before: None,
            oplog_index: OplogIndex::from_u64(2),
            idempotency_key: Some(still_pending),
            manual_update_target_revision: None,
            operation: None,
            caller_waits: true,
            creation_record: None,
        }]
        .into(),
        ..AgentStatusRecord::default()
    };

    assert_eq!(
        invocation_keys_to_fail(&status, Some(&rejected), false),
        vec![rejected]
    );
    assert_eq!(
        invocation_keys_to_fail(&status, None, true),
        vec![still_pending]
    );
}

#[test]
fn giving_up_after_a_recorded_result_fails_only_the_other_invocations() {
    let current = InvocationId(Uuid::new_v4());
    let queued = InvocationId(Uuid::new_v4());
    let status = AgentStatusRecord {
        pending_invocations: vec![PendingInvocationRef {
            ancestors_here: Default::default(),
            timestamp: Timestamp::now_utc(),
            not_before: None,
            oplog_index: OplogIndex::from_u64(2),
            idempotency_key: Some(queued),
            manual_update_target_revision: None,
            operation: None,
            caller_waits: true,
            creation_record: None,
        }]
        .into(),
        ..status_with_current_key(AgentStatus::Running, &current)
    };

    assert_eq!(
        invocation_keys_failed_on_giving_up(&status, Some(&current), true),
        vec![queued],
        "the invocation that recorded its result keeps it"
    );
    assert_eq!(
        invocation_keys_failed_on_giving_up(&status, Some(&current), false),
        vec![current, queued],
        "without a recorded result the current invocation fails first"
    );
}

#[test]
fn startup_charge_revision_uses_last_known_without_pending_update() {
    let last_known = ComponentRevision::INITIAL.next().unwrap();
    assert_eq!(
        component_charge_revision(None, last_known),
        last_known,
        "with no pending update the worker instantiates the last known revision"
    );
}

#[test]
fn startup_charge_revision_uses_pending_update_target() {
    let last_known = ComponentRevision::INITIAL;
    let target = ComponentRevision::INITIAL.next().unwrap();
    assert_eq!(
        component_charge_revision(Some(target), last_known),
        target,
        "at startup a queued pending update is applied by loading its target revision, so the charge must key to the target, not the last known revision"
    );
}

#[test]
fn classify_target_charge_charges_resolved_target() {
    assert_eq!(
        classify_target_charge(&Ok(ResolvedComponentCharge {
            module_bytes: 4096,
            initial_linear_memory_bytes: 8192,
            reserved_linear_memory_bytes: 16384,
            supported: true,
        })),
        TargetChargeAction::ChargeTarget(ResolvedComponentCharge {
            module_bytes: 4096,
            initial_linear_memory_bytes: 8192,
            reserved_linear_memory_bytes: 16384,
            supported: true,
        }),
        "a resolved target is charged with its own module size"
    );
}

#[test]
fn classify_target_charge_falls_back_for_unsupported_target_even_when_oversized() {
    assert_eq!(
        classify_target_charge(&Ok(ResolvedComponentCharge {
            module_bytes: 4096,
            initial_linear_memory_bytes: 4 * 1024 * 1024 * 1024,
            reserved_linear_memory_bytes: 4 * 1024 * 1024 * 1024,
            supported: false,
        })),
        TargetChargeAction::FallBackToCurrent,
    );
}

#[test]
fn classify_target_charge_retries_when_the_component_service_is_unavailable() {
    let unavailable = Err(WorkerExecutorError::ComponentServiceUnavailable {
        component_id: ComponentId(uuid::Uuid::new_v4()),
        component_revision: Some(ComponentRevision::new(2).unwrap()),
        reason: "transport".to_string(),
    });
    assert_eq!(
        classify_target_charge(&unavailable),
        TargetChargeAction::Retry,
        "the start passes an unavailable component service on without failing the update, so create_instance may still load the target"
    );
}

#[test]
fn classify_target_charge_falls_back_for_a_target_that_does_not_exist() {
    let not_found = Err(WorkerExecutorError::ComponentNotFound {
        component_id: ComponentId(uuid::Uuid::new_v4()),
    });
    assert_eq!(
        classify_target_charge(&not_found),
        TargetChargeAction::FallBackToCurrent,
        "the start fails the update of a target that does not exist and loads the current revision"
    );
}

#[test]
fn classify_target_charge_falls_back_for_a_refused_target() {
    let refused = Err(WorkerExecutorError::ComponentServiceRefused {
        component_id: ComponentId(uuid::Uuid::new_v4()),
        component_revision: Some(ComponentRevision::new(2).unwrap()),
        kind: golem_service_base::error::worker_executor::ComponentServiceRefusal::Unauthorized,
        reason: "unauthorized".to_string(),
    });
    assert_eq!(
        classify_target_charge(&refused),
        TargetChargeAction::FallBackToCurrent,
        "the start fails the update of a refused target and loads the current revision"
    );
}

#[test]
fn classify_target_charge_falls_back_for_any_other_error() {
    let other = Err(WorkerExecutorError::runtime(
        "component metadata cannot be parsed",
    ));
    assert_eq!(
        classify_target_charge(&other),
        TargetChargeAction::FallBackToCurrent,
        "the start fails the update for any other fetch error and loads the current revision, so a retry would never end"
    );
}

#[test]
fn interrupt_retry_decision_matrix() {
    fn decision(kind: InterruptKind, reacquire_permits: bool) -> RetryDecision {
        PendingWorkerInterrupt {
            kind,
            reacquire_permits,
            unload_request: UnloadRequest::ordinary(UnloadReason::from_interrupt(kind)),
            establishment: InterruptEstablishment::ready(),
        }
        .retry_decision()
    }

    // Restart-like interrupts retry immediately.
    assert_eq!(
        decision(InterruptKind::Restart, false),
        RetryDecision::Immediate
    );
    assert_eq!(
        decision(InterruptKind::Jump, false),
        RetryDecision::Immediate
    );

    // Explicit interrupts remain terminal.
    assert_eq!(
        decision(InterruptKind::Interrupt(Timestamp::now_utc()), false),
        RetryDecision::None
    );
    // Suspensions stop unless a newer wakeup supersedes them.
    let suspend_timestamp = Timestamp::now_utc();
    assert_eq!(
        decision(InterruptKind::Suspend(suspend_timestamp), false),
        RetryDecision::TryStop(suspend_timestamp)
    );
    // A lost shard is terminal here: a retry in place would reopen the oplog with the same
    // stale epoch, and the agent belongs to the shard's new owner now.
    assert_eq!(
        decision(InterruptKind::ShardLost, false),
        RetryDecision::None
    );
    assert_eq!(
        UnloadReason::from_interrupt(InterruptKind::ShardLost),
        UnloadReason::ShardLost
    );

    // Permit reacquisition overrides the kind-based decision for every kind.
    for kind in [
        InterruptKind::Restart,
        InterruptKind::Jump,
        InterruptKind::Interrupt(Timestamp::now_utc()),
        InterruptKind::Suspend(Timestamp::now_utc()),
        InterruptKind::ShardLost,
    ] {
        assert_eq!(
            decision(kind, true),
            RetryDecision::ReacquirePermits,
            "reacquire_permits must override the kind-based decision"
        );
    }
}

#[test]
fn interrupt_terminality_matrix() {
    fn terminal(kind: InterruptKind) -> bool {
        PendingWorkerInterrupt {
            kind,
            reacquire_permits: false,
            unload_request: UnloadRequest::ordinary(UnloadReason::from_interrupt(kind)),
            establishment: InterruptEstablishment::ready(),
        }
        .is_terminal()
    }

    assert!(!terminal(InterruptKind::Restart));
    assert!(!terminal(InterruptKind::Jump));
    assert!(terminal(InterruptKind::Interrupt(Timestamp::now_utc())));
    assert!(terminal(InterruptKind::Suspend(Timestamp::now_utc())));
    assert!(terminal(InterruptKind::ShardLost));
}

#[test]
fn terminal_interrupt_claim_is_released_after_a_worker_generation() {
    let mut state = WorkerInterruptState::Idle;
    assert!(state.queue(PendingWorkerInterrupt {
        kind: InterruptKind::Suspend(Timestamp::now_utc()),
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Suspend),
        establishment: InterruptEstablishment::ready(),
    }));
    assert!(state.take().is_some());
    assert!(!state.queue(PendingWorkerInterrupt {
        kind: InterruptKind::Restart,
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Restart),
        establishment: InterruptEstablishment::ready(),
    }));

    state.reset_terminal_for_new_generation();

    assert!(state.queue(PendingWorkerInterrupt {
        kind: InterruptKind::Restart,
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Restart),
        establishment: InterruptEstablishment::ready(),
    }));
}

#[test]
fn a_later_terminal_request_has_its_own_establishment_after_claim() {
    let claimed = PendingWorkerInterrupt {
        kind: InterruptKind::Suspend(Timestamp::now_utc()),
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Suspend),
        establishment: InterruptEstablishment::ready(),
    };
    let mut state = WorkerInterruptState::Pending(claimed.clone());
    assert!(state.claim_pending_terminal().is_some());
    assert!(matches!(state, WorkerInterruptState::TerminalClaimed));
    assert!(state.claim_pending_terminal().is_none());

    let later = PendingWorkerInterrupt {
        kind: InterruptKind::Interrupt(Timestamp::now_utc()),
        unload_request: UnloadRequest::ordinary(UnloadReason::Interrupt),
        establishment: InterruptEstablishment::ready(),
        ..claimed
    };
    assert!(state.queue(later.clone()));
    state.reset_terminal_for_new_generation();
    let actual = state.claim_pending_terminal().unwrap();
    assert_eq!(actual.kind, later.kind);
    assert!(Arc::ptr_eq(&actual.establishment, &later.establishment));
}

#[test]
fn terminal_interrupt_can_be_queued_for_a_resuming_claimed_generation() {
    let mut state = WorkerInterruptState::Pending(PendingWorkerInterrupt {
        kind: InterruptKind::Interrupt(Timestamp::now_utc()),
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Interrupt),
        establishment: InterruptEstablishment::ready(),
    });
    assert!(state.take().is_some());
    assert!(matches!(state, WorkerInterruptState::TerminalClaimed));

    let delete_interrupt = PendingWorkerInterrupt {
        kind: InterruptKind::Interrupt(Timestamp::now_utc()),
        reacquire_permits: false,
        unload_request: UnloadRequest::ordinary(UnloadReason::Deleting),
        establishment: InterruptEstablishment::ready(),
    };
    assert!(state.queue(delete_interrupt));
    assert!(matches!(state, WorkerInterruptState::Pending(_)));
    state.reset_terminal_for_new_generation();
    assert!(matches!(state, WorkerInterruptState::Pending(_)));
    let claimed = state.take().unwrap();
    assert_eq!(claimed.unload_request.reason, UnloadReason::Deleting);
    assert!(matches!(state, WorkerInterruptState::TerminalClaimed));
}

#[test]
fn create_admission_decides_exclusivity_and_compares_retry_fields_as_maps() {
    use super::acquisition::{CreateDecision, CreateIdentity, decide_create};
    let request = CreateRequest::new(
        CreateRequestKind::Exclusive,
        Some(IdempotencyKey::new("create-1".into())),
        Caller::anonymous(),
        &InvocationContextStack::fresh(),
    );
    let env = vec![("A".into(), "one".into()), ("B".into(), "two".into())];
    let config = vec![
        AgentConfigEntryDto {
            path: vec!["left".into()],
            value: serde_json::json!({"count": 3, "name": "first"}).into(),
        },
        AgentConfigEntryDto {
            path: vec!["right".into()],
            value: serde_json::json!(7).into(),
        },
    ];
    let decide = |incoming_request: &CreateRequest,
                  key: Option<&str>,
                  incoming_env: &[(String, String)],
                  incoming_config: &[AgentConfigEntryDto],
                  exclusive| {
        decide_create(
            Some(CreateIdentity {
                request: &request,
                canonical_key: Some("Counter(17)"),
                constructor_parameters: Some("17"),
                env: &env,
                config: &config,
            }),
            CreateIdentity {
                request: incoming_request,
                canonical_key: key,
                constructor_parameters: Some("17"),
                env: incoming_env,
                config: incoming_config,
            },
            exclusive,
        )
    };
    assert_eq!(
        decide_create(
            None,
            CreateIdentity {
                request: &request,
                canonical_key: Some("Counter(17)"),
                constructor_parameters: Some("17"),
                env: &env,
                config: &config,
            },
            true,
        ),
        CreateDecision::Created
    );
    let mut retry = CreateRequest::new(
        request.kind,
        request.idempotency_key.clone(),
        request.caller.clone(),
        &InvocationContextStack::fresh(),
    );
    assert_eq!(
        decide(&retry, Some("Counter(17)"), &env, &config, true),
        CreateDecision::IdempotentRetry
    );
    // An agent without a key gets its ID from the request alone, so a retry with other
    // constructor parameters reaches the same ID and must conflict.
    let unkeyed = |parameters| {
        decide_create(
            Some(CreateIdentity {
                request: &request,
                canonical_key: None,
                constructor_parameters: Some("17"),
                env: &env,
                config: &config,
            }),
            CreateIdentity {
                request: &retry,
                canonical_key: None,
                constructor_parameters: Some(parameters),
                env: &env,
                config: &config,
            },
            true,
        )
    };
    assert_eq!(unkeyed("17"), CreateDecision::IdempotentRetry);
    assert_eq!(unkeyed("18"), CreateDecision::IdempotencyKeyConflict);
    let reversed_env: Vec<_> = env.iter().cloned().rev().collect();
    let reversed_config: Vec<_> = config.iter().cloned().rev().collect();
    assert_eq!(
        decide(
            &retry,
            Some("Counter(17)"),
            &reversed_env,
            &reversed_config,
            true
        ),
        CreateDecision::IdempotentRetry
    );
    let mut changed_env = env.clone();
    changed_env[1].1 = "changed".into();
    let mut changed_config = config.clone();
    changed_config[1].value = serde_json::json!(8).into();
    for decision in [
        decide(&retry, Some("Counter(18)"), &env, &config, true),
        decide(&retry, None, &env, &config, true),
        decide(&retry, Some("Counter(17)"), &changed_env, &config, true),
        decide(&retry, Some("Counter(17)"), &env, &changed_config, true),
        decide(&retry, Some("Counter(17)"), &env[..1], &config, true),
        decide(&retry, Some("Counter(17)"), &env, &config[..1], true),
    ] {
        assert_eq!(decision, CreateDecision::IdempotencyKeyConflict);
    }
    retry.kind = CreateRequestKind::GetOrCreate;
    assert_eq!(
        decide(&retry, Some("Counter(17)"), &env, &config, true),
        CreateDecision::IdempotencyKeyConflict
    );
    retry.kind = request.kind;
    retry.caller = crate::test_callers::sample_caller();
    assert_eq!(
        decide(&retry, Some("Counter(17)"), &env, &config, true),
        CreateDecision::IdempotencyKeyConflict
    );
    retry.idempotency_key = None;
    retry.caller = request.caller.clone();
    assert_eq!(
        decide(&retry, Some("Counter(17)"), &env, &config, true),
        CreateDecision::AlreadyExists
    );
    retry.idempotency_key = Some(IdempotencyKey::new("create-2".into()));
    assert_eq!(
        decide(&retry, Some("Counter(17)"), &env, &config, true),
        CreateDecision::AlreadyExists
    );
    assert_eq!(
        decide(
            &retry,
            Some("Counter(17)"),
            &changed_env,
            &changed_config,
            false
        ),
        CreateDecision::Joined
    );
}

#[test]
fn create_admission_compares_callers_as_records() {
    use super::acquisition::{CreateDecision, CreateIdentity, decide_create};
    use golem_common::model::caller::{Claims, Principal, UserPrincipal};

    let stored = CreateRequest::new(
        CreateRequestKind::Exclusive,
        Some(IdempotencyKey::new("create-1".into())),
        crate::test_callers::sample_caller(),
        &InvocationContextStack::fresh(),
    );
    let decide = |incoming: &CreateRequest| {
        decide_create(
            Some(CreateIdentity {
                request: &stored,
                canonical_key: Some("Counter(17)"),
                constructor_parameters: None,
                env: &[],
                config: &[],
            }),
            CreateIdentity {
                request: incoming,
                canonical_key: Some("Counter(17)"),
                constructor_parameters: None,
                env: &[],
                config: &[],
            },
            true,
        )
    };

    // The same caller is a retry.
    let mut same = stored.clone();
    assert_eq!(decide(&same), CreateDecision::IdempotentRetry);

    // A caller that differs only in its claims is another request under the same key.
    let Principal::User(user) = crate::test_callers::user_principal() else {
        unreachable!()
    };
    same.caller.original = Principal::User(UserPrincipal {
        claims: Claims::from_json(user.claims.as_json().replace(',', ", ")).unwrap(),
        ..user
    });
    assert_eq!(decide(&same), CreateDecision::IdempotencyKeyConflict);
}

#[test]
fn create_intent_records_the_kind_and_only_the_key_that_identifies_the_create() {
    let key = IdempotencyKey::new("create-key".to_string());
    let creator = golem_common::model::AgentId::from_parts(9, 1);
    let ancestors: golem_common::base_model::InvocationAncestors = [(
        creator,
        golem_common::base_model::AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(3))),
    )]
    .into_iter()
    .collect();
    let caller = Caller::anonymous();
    let context = InvocationContextStack::fresh();
    let component_id = ComponentId(Uuid::from_u128(1));
    let keyed = NewOwner {
        component_id: Some(component_id),
        constructor: None,
        keyed: true,
        standalone_tool: None,
    };
    let unkeyed = NewOwner::untyped(component_id);
    let recorded = |intent: CreateIntent| {
        let request = intent.request(caller.clone(), &context);
        (request.kind, request.idempotency_key)
    };
    let invocation = |owner: &NewOwner| CreateIntent::Invocation {
        owner: owner.clone(),
        idempotency_key: Some(key.clone()),
        invocation: None,
        ancestors: ancestors.clone(),
    };
    let create = |owner: &NewOwner, exclusive| CreateIntent::Create {
        owner: owner.clone(),
        exclusive,
        idempotency_key: Some(key.clone()),
        ancestors: ancestors.clone(),
    };

    assert_eq!(
        recorded(CreateIntent::Existing),
        (CreateRequestKind::GetOrCreate, None)
    );
    // A keyed owner's ID derives from its key, not from the invocation's idempotency key.
    assert_eq!(
        recorded(invocation(&keyed)),
        (CreateRequestKind::GetOrCreate, None)
    );
    // An owner without a key may have an ID that the caller derived from the invocation's key.
    assert_eq!(
        recorded(invocation(&unkeyed)),
        (CreateRequestKind::Unkeyed, Some(key.clone()))
    );
    assert_eq!(
        recorded(create(&keyed, true)),
        (CreateRequestKind::Exclusive, Some(key.clone()))
    );
    assert_eq!(
        recorded(create(&keyed, false)),
        (CreateRequestKind::GetOrCreate, Some(key.clone()))
    );
    assert_eq!(
        recorded(create(&unkeyed, false)),
        (CreateRequestKind::Unkeyed, Some(key.clone()))
    );
    assert_eq!(
        recorded(create(&unkeyed, true)),
        (CreateRequestKind::Unkeyed, Some(key.clone()))
    );
    // The Create entry records the ancestry of the creating call, which its constructor runs
    // with. A caller that only reaches an existing owner creates nothing.
    let recorded_ancestors =
        |intent: CreateIntent| intent.request(caller.clone(), &context).ancestors;
    assert_eq!(recorded_ancestors(invocation(&keyed)), ancestors);
    assert_eq!(recorded_ancestors(create(&unkeyed, true)), ancestors);
    assert!(recorded_ancestors(CreateIntent::Existing).is_empty());
}

fn pending(key: &InvocationId, not_before: Option<Timestamp>) -> PendingInvocationRef {
    PendingInvocationRef {
        ancestors_here: Default::default(),
        timestamp: Timestamp::from(1_000),
        not_before,
        oplog_index: OplogIndex::from_u64(2),
        idempotency_key: Some(*key),
        manual_update_target_revision: None,
        operation: None,
        caller_waits: true,
        creation_record: None,
    }
}

fn pending_status(begun: bool, entries: Vec<PendingInvocationRef>) -> AgentStatusRecord {
    AgentStatusRecord {
        ephemeral_execution_begun: begun,
        pending_invocations: entries.into(),
        ..AgentStatusRecord::default()
    }
}

#[test]
fn ephemeral_start_waits_for_scheduled_work_and_ignores_the_constructor_reservation() {
    use invocation_loop::{EphemeralStart, ephemeral_start_decision};

    let init = InvocationId(Uuid::from_u128(5));
    let method = InvocationId(Uuid::new_v4());
    let immediate = InvocationId(Uuid::new_v4());
    let now = Timestamp::from(10_000);
    let later = Some(Timestamp::from(20_000));
    let earlier = Some(Timestamp::from(5_000));
    let decide =
        |begun, entries| ephemeral_start_decision(&pending_status(begun, entries), &init, now);

    // The constructor reservation is always due, but it must not make scheduled work due.
    assert_eq!(
        decide(false, vec![pending(&init, None), pending(&method, later)]),
        EphemeralStart::NotDue
    );
    assert_eq!(
        decide(false, vec![pending(&init, None), pending(&method, earlier)]),
        EphemeralStart::Begin
    );
    assert_eq!(
        decide(
            false,
            vec![pending(&method, later), pending(&immediate, None)]
        ),
        EphemeralStart::Begin
    );
    // A creation for an immediate invocation starts as before.
    assert_eq!(
        decide(false, vec![pending(&init, None)]),
        EphemeralStart::Begin
    );
    // Cancellation withdrew everything a never-started agent had.
    assert_eq!(decide(false, vec![]), EphemeralStart::Withdrawn);
    // A begun agent keeps today's behavior, whatever is pending.
    assert_eq!(
        decide(true, vec![pending(&method, later)]),
        EphemeralStart::Begin
    );
    assert_eq!(decide(true, vec![]), EphemeralStart::Begin);

    // An inspection never starts an agent whose start would come before its accepted work.
    let inspect = |begun, entries| {
        invocation_loop::ephemeral_inspection_may_start(&pending_status(begun, entries), &init, now)
    };
    assert!(!inspect(false, vec![pending(&init, None)]));
    assert!(!inspect(
        false,
        vec![pending(&init, None), pending(&method, later)]
    ));
    assert!(inspect(
        false,
        vec![pending(&init, None), pending(&method, earlier)]
    ));
    assert!(inspect(true, vec![]));
}

#[test]
fn only_a_never_started_ephemeral_agent_with_scheduled_or_no_work_may_start_cold() {
    use acquisition::never_started_ephemeral_admission;

    let init = InvocationId(Uuid::from_u128(5));
    let method = InvocationId(Uuid::new_v4());
    let other = InvocationId(Uuid::new_v4());
    let later = Some(Timestamp::from(20_000));
    let admit = |status: AgentStatusRecord| never_started_ephemeral_admission(&status, Some(&init));

    assert_eq!(
        admit(pending_status(
            false,
            vec![pending(&init, None), pending(&method, later)]
        )),
        Some(Some(method))
    );
    assert_eq!(
        admit(pending_status(false, vec![pending(&init, None)])),
        Some(None)
    );
    // An immediate invocation accepted before a loss stays fail-stop.
    assert_eq!(
        admit(pending_status(
            false,
            vec![pending(&init, None), pending(&method, None)]
        )),
        None
    );
    assert_eq!(
        admit(pending_status(
            false,
            vec![
                pending(&init, None),
                pending(&method, later),
                pending(&other, later)
            ]
        )),
        None
    );
    // Cancellation withdrew the constructor: nothing may run the method uninitialized.
    assert_eq!(
        admit(AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(4),
            ..pending_status(false, vec![pending(&method, later)])
        }),
        None
    );
    // A withdrawn constructor reservation leaves entries after Create; a crash that left only
    // Create is repaired by appending the reservation, so it may still be admitted.
    assert_eq!(
        admit(AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(4),
            ..pending_status(false, vec![])
        }),
        None
    );
    assert_eq!(
        admit(AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(1),
            ..pending_status(false, vec![])
        }),
        Some(None)
    );
    // An owner without a constructor needs no reservation.
    assert_eq!(
        never_started_ephemeral_admission(
            &pending_status(false, vec![pending(&method, later)]),
            None
        ),
        Some(Some(method))
    );
    assert_eq!(
        admit(pending_status(
            true,
            vec![pending(&init, None), pending(&method, later)]
        )),
        None
    );
    assert_eq!(
        admit(AgentStatusRecord {
            status: AgentStatus::Failed,
            ..pending_status(false, vec![pending(&init, None), pending(&method, later)])
        }),
        None
    );
}

#[test]
fn the_snapshot_kind_of_an_agent_type_overrides_the_server_default_and_an_unset_kind_takes_it() {
    use acquisition::resolve_snapshot_kind;
    use golem_common::base_model::agent::{
        EnabledSnapshotting, SnapshotKind, Snapshotting, SnapshottingConfig,
    };
    use golem_common::base_model::component_metadata::KnownExports;
    use golem_common::model::agent::{
        AgentMode, AgentTypeName, ParsedAgentKey, ResolvedOwnerContext,
    };
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::schema::TypedSchemaValue;
    use golem_common::schema::agent::{
        AgentConstructorSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    };
    use golem_common::schema::graph::SchemaGraph;
    use golem_common::schema::schema_type::SchemaType;
    use golem_schema::Empty;
    use std::collections::BTreeMap;

    let metadata = |snapshotting: Snapshotting| {
        ComponentMetadata::from_parts(
            KnownExports::default(),
            Vec::new(),
            vec![AgentTypeSchema {
                kind: AgentTypeKind::Regular,
                type_name: AgentTypeName("Counter".to_string()),
                description: String::new(),
                source_language: String::new(),
                schema: SchemaGraph::empty(),
                constructor: AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(Vec::new()),
                },
                methods: Vec::new(),
                dependencies: Vec::new(),
                mode: AgentMode::Durable,
                serial: true,
                http_mount: None,
                snapshotting,
                config: Vec::new(),
                a2a: None,
            }],
            BTreeMap::new(),
        )
    };
    let enabled = |kind: Option<SnapshotKind>| {
        metadata(Snapshotting::Enabled(EnabledSnapshotting {
            trigger: SnapshottingConfig::Default(Empty {}),
            kind,
        }))
    };
    let counter = ResolvedOwnerContext::Agent(Box::new(ParsedAgentKey::new(
        AgentTypeName("Counter".to_string()),
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(Vec::new())),
            SchemaValue::Record { fields: Vec::new() },
        ),
    )));
    use SnapshotKind::{Application, RuntimeImage};

    for (declared, default, expected) in [
        (Some(RuntimeImage), Application, RuntimeImage),
        (Some(Application), RuntimeImage, Application),
        (None, Application, Application),
        (None, RuntimeImage, RuntimeImage),
    ] {
        assert_eq!(
            resolve_snapshot_kind(default, &counter, &enabled(declared)),
            expected,
            "declared {declared:?} with the server default {default:?}"
        );
    }
    assert_eq!(
        resolve_snapshot_kind(
            RuntimeImage,
            &counter,
            &metadata(Snapshotting::Disabled(Empty {}))
        ),
        RuntimeImage,
        "an agent type without snapshots declares no kind"
    );
    assert_eq!(
        resolve_snapshot_kind(
            RuntimeImage,
            &ResolvedOwnerContext::OplogProcessor,
            &enabled(Some(RuntimeImage))
        ),
        Application,
        "an oplog processor has no agent type and takes application snapshots"
    );

    use crate::services::golem_config::SnapshotPolicy;
    let every_second = SnapshotPolicy::EveryNInvocation { count: 2 };
    for (declared, default, expected) in [
        (None, RuntimeImage, true),
        (None, Application, false),
        (Some(RuntimeImage), Application, true),
        (Some(Application), RuntimeImage, false),
    ] {
        assert_eq!(
            acquisition::takes_runtime_images(&every_second, default, &counter, &enabled(declared)),
            expected,
            "enabled snapshotting with the declared {declared:?} and the server default {default:?}"
        );
    }
    assert!(
        !acquisition::takes_runtime_images(
            &SnapshotPolicy::Disabled,
            RuntimeImage,
            &counter,
            &enabled(Some(RuntimeImage))
        ),
        "the default trigger takes no images when the server default policy is disabled"
    );
    assert!(
        !acquisition::takes_runtime_images(
            &every_second,
            RuntimeImage,
            &counter,
            &metadata(Snapshotting::Disabled(Empty {}))
        ),
        "an agent type with disabled snapshotting takes no images under the image default"
    );
    assert!(
        !acquisition::takes_runtime_images(
            &every_second,
            RuntimeImage,
            &ResolvedOwnerContext::OplogProcessor,
            &enabled(Some(RuntimeImage))
        ),
        "an oplog processor takes no images"
    );
}
