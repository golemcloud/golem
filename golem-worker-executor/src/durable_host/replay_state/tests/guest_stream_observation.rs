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

#[test]
async fn replay_start_claim_cannot_cross_a_guest_stream_observation() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        consumer_observation(0, true, false),
        start_now(),
        end_for(3, 42),
    ])
    .await;
    let mut claim = Box::pin(rs.claim_concurrent_start(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
    ));
    assert!(futures::poll!(claim.as_mut()).is_pending());
    let barrier = rs
        .await_stream_observation(OplogIndex::from_u64(2))
        .await
        .unwrap();
    assert!(futures::poll!(claim.as_mut()).is_pending());
    barrier.acknowledge();
    let handle = claim.await.unwrap();
    assert!(
        matches!(rs.await_resolution(handle).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(4))
    );
}

#[test]
#[test_r::timeout("10s")]
async fn guest_stream_observation_waits_for_unreached_direct_calls() {
    for terminal in [false, true] {
        let mut start = start_now();
        let OplogEntry::Start { invocation_id, .. } = &mut start else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            start,
            end_for(3, 42),
            consumer_observation(0, true, terminal),
            remove_retry_policy(),
        ])
        .await;
        enter_invocation(&rs).await;
        let order = GuestReadOrder {
            anchor: OplogIndex::from_u64(2),
        };
        let mut delivery =
            Box::pin(rs.await_guest_stream_observation(OplogIndex::from_u64(5), Some(order)));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), delivery.as_mut())
                .await
                .is_err()
        );
        let ReplayStartClaimOutcome::Claimed { handle: call, .. } = rs
            .claim_start_or_replay_end(
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .with_invocation_id(Some(test_invocation_id(7))),
            )
            .await
            .unwrap()
        else {
            panic!("recorded direct call must be claimed")
        };
        let barrier = delivery.await.unwrap();
        // A direct call can finish with the native read holding the advance gate.
        assert!(
            matches!(rs.await_resolution(call).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(4))
        );
        barrier.acknowledge();
        assert_eq!(
            rs.get_oplog_entry(None).await.unwrap().0,
            OplogIndex::from_u64(6)
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn guest_stream_observation_waits_for_same_invocation_claims_only() {
    for same_invocation in [false, true] {
        let mut start = start_now();
        let OplogEntry::Start { invocation_id, .. } = &mut start else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            start,
            end_for(3, 42),
            consumer_observation(0, true, false),
            remove_retry_policy(),
        ])
        .await;
        enter_invocation(&rs).await;
        let order = GuestReadOrder {
            anchor: OplogIndex::from_u64(if same_invocation { 2 } else { 10 }),
        };
        let mut delivery =
            Box::pin(rs.await_guest_stream_observation(OplogIndex::from_u64(5), Some(order)));
        if same_invocation {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), delivery.as_mut())
                    .await
                    .is_err()
            );
        }
        let claim = rs.claim_start_or_replay_end(
            StartClaim::unowned(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .with_invocation_id(Some(test_invocation_id(7))),
        );
        let (barrier, outcome) = if same_invocation {
            let outcome = claim.await.unwrap();
            (delivery.await.unwrap(), outcome)
        } else {
            (delivery.await.unwrap(), claim.await.unwrap())
        };
        let ReplayStartClaimOutcome::Claimed { handle: call, .. } = outcome else {
            panic!("recorded deferred call must be claimed")
        };
        assert!(matches!(
            rs.await_resolution(call).await.unwrap(),
            Resolution::Completed { .. }
        ));
        barrier.acknowledge();
    }
}

#[test]
#[test_r::timeout("10s")]
async fn guest_stream_observation_waits_for_host_internal_claims_or_adoption() {
    for cancelled in [false, true] {
        let mut outer = start_named(HostFunctionName::P3MonotonicClockWaitFor);
        let mut child = owned_start_now(3);
        for start in [&mut outer, &mut child] {
            let OplogEntry::Start { invocation_id, .. } = start else {
                unreachable!()
            };
            *invocation_id = Some(test_invocation_id(7));
        }
        // Recovery, AgentInvocationStarted=2, Start A=3, Start B=4 (parent A), End B=5,
        // terminal A=6, observation=7. Both Starts carry the same import id, including its
        // ordinal.
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            outer,
            child,
            end_for(4, 43),
            if cancelled {
                cancelled_for(3)
            } else {
                end_for(3, 42)
            },
            consumer_observation(0, true, true),
            remove_retry_policy(),
        ])
        .await;
        enter_invocation(&rs).await;
        let order = GuestReadOrder {
            anchor: OplogIndex::from_u64(2),
        };
        let mut delivery =
            Box::pin(rs.await_guest_stream_observation(OplogIndex::from_u64(7), Some(order)));
        assert!(futures::poll!(delivery.as_mut()).is_pending());
        let ReplayStartClaimOutcome::Claimed { handle: outer, .. } = rs
            .claim_start_or_replay_end(
                StartClaim::unowned(
                    &HostFunctionName::P3MonotonicClockWaitFor,
                    &DurableFunctionType::ReadLocal,
                )
                .with_invocation_id(Some(test_invocation_id(7)))
                .with_host_internal_calls(HostInternalCalls::ClaimedBeforeResolution),
            )
            .await
            .unwrap()
        else {
            panic!("recorded import must be claimed")
        };
        assert_eq!(outer.start_idx(), OplogIndex::from_u64(3));
        if !cancelled {
            assert!(futures::poll!(delivery.as_mut()).is_pending());
            let ReplayStartClaimOutcome::Claimed { handle: child, .. } = rs
                .claim_start_or_replay_end(
                    StartClaim::owned(
                        &HostFunctionName::MonotonicClockNow,
                        &DurableFunctionType::ReadLocal,
                        OplogIndex::from_u64(3),
                    )
                    .with_invocation_id(Some(test_invocation_id(7))),
                )
                .await
                .unwrap()
            else {
                panic!("recorded internal call must be claimed")
            };
            assert_eq!(child.start_idx(), OplogIndex::from_u64(4));
            assert!(
                matches!(rs.await_resolution(child).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5))
            );
        }
        let barrier = delivery.await.unwrap();
        match rs.await_resolution(outer).await.unwrap() {
            Resolution::Cancelled { partial: None, .. } => assert!(cancelled),
            Resolution::Completed { end_idx, .. } => {
                assert!(!cancelled);
                assert_eq!(end_idx, OplogIndex::from_u64(6));
            }
            other => panic!("unexpected import resolution {other:?}"),
        }
        barrier.acknowledge();
        assert_eq!(
            rs.get_oplog_entry(None).await.unwrap().0,
            OplogIndex::from_u64(8)
        );
    }
}

/// A read recorded while an import is still open: `Start` A=3, its child `Start` B=4, `End` B=5,
/// observation=6, then the `End` of A, or no terminal at all when the run crashed first.
async fn open_import_before_observation(completes_later: bool) -> ReplayState {
    let mut outer = start_named(HostFunctionName::P3MonotonicClockWaitFor);
    let mut child = owned_start_now(3);
    for start in [&mut outer, &mut child] {
        let OplogEntry::Start { invocation_id, .. } = start else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
    }
    let mut entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        outer,
        child,
        end_for(4, 43),
        consumer_observation(0, true, false),
    ];
    if completes_later {
        entries.push(end_for(3, 42));
    }
    let rs = replay_state_over(entries).await;
    enter_invocation(&rs).await;
    rs
}

async fn claim_open_import(
    rs: &ReplayState,
    host_internal_calls: HostInternalCalls,
) -> ReplayCallHandle {
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(
            StartClaim::unowned(
                &HostFunctionName::P3MonotonicClockWaitFor,
                &DurableFunctionType::ReadLocal,
            )
            .with_invocation_id(Some(test_invocation_id(7)))
            .with_host_internal_calls(host_internal_calls),
        )
        .await
        .unwrap()
    else {
        panic!("recorded import must be claimed")
    };
    handle
}

/// Such an import claims its host-internal calls only after it resolves. While its terminal lies
/// behind the read, or was never recorded, waiting for those calls would block the read forever.
#[test]
#[test_r::timeout("10s")]
async fn guest_stream_observation_passes_an_open_import_that_resolves_before_its_host_internal_call()
 {
    for completes_later in [false, true] {
        let rs = open_import_before_observation(completes_later).await;
        let order = GuestReadOrder {
            anchor: OplogIndex::from_u64(2),
        };
        let mut delivery =
            Box::pin(rs.await_guest_stream_observation(OplogIndex::from_u64(6), Some(order)));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), delivery.as_mut())
                .await
                .is_err(),
            "the read must wait for the import itself"
        );
        let outer = claim_open_import(&rs, HostInternalCalls::ClaimedAfterResolution).await;
        tokio::time::timeout(Duration::from_secs(2), delivery)
            .await
            .expect("the read must not wait for the host-internal call of the open import")
            .unwrap()
            .acknowledge();
        if completes_later {
            assert!(
                matches!(rs.await_resolution(outer).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(7))
            );
        }
        // The recorded child stays available to the import.
        let ReplayStartClaimOutcome::Claimed { handle: child, .. } = rs
            .claim_start_or_replay_end(
                StartClaim::owned(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                    OplogIndex::from_u64(3),
                )
                .with_invocation_id(Some(test_invocation_id(7))),
            )
            .await
            .unwrap()
        else {
            panic!("recorded internal call must be claimed")
        };
        assert_eq!(child.start_idx(), OplogIndex::from_u64(4));
        assert!(
            matches!(rs.await_resolution(child).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5))
        );
    }
}

/// A guest call in an open scope, and a host-internal call that its import claims before it
/// resolves, are both claimed without the read, so the read waits for them.
#[test]
#[test_r::timeout("10s")]
async fn guest_stream_observation_waits_for_a_call_claimed_before_its_open_owner_resolves() {
    for host_internal_calls in [
        HostInternalCalls::None,
        HostInternalCalls::ClaimedBeforeResolution,
    ] {
        let rs = open_import_before_observation(true).await;
        let _owner = claim_open_import(&rs, host_internal_calls).await;
        let order = GuestReadOrder {
            anchor: OplogIndex::from_u64(2),
        };
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                rs.await_guest_stream_observation(OplogIndex::from_u64(6), Some(order)),
            )
            .await
            .is_err(),
            "host-internal calls: {host_internal_calls:?}"
        );
    }
}
