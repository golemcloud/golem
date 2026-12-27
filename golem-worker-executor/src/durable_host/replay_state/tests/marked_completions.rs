use super::*;
use golem_common::serialization::serialize;
use test_r::test;

async fn acknowledge_delivery(replay: &ReplayState, start: u64, marker: u64) {
    let barrier = replay
        .await_completion_delivery(
            OplogIndex::from_u64(start),
            OplogIndex::from_u64(marker),
            None,
        )
        .await
        .unwrap();
    assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(marker));
    barrier.acknowledge();
}

#[test]
#[test_r::timeout("10s")]
async fn outstanding_marked_calls_resolve_before_ordered_delivery() {
    let (replay, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        start_now(),
        end_for(4, 109),
        end_for(3, 73),
        end_for(2, 41),
        delivered_for(2),
        delivered_for(3),
        delivered_for(4),
    ])
    .await;

    let mut handles = Vec::new();
    for start in [2, 3, 4] {
        let handle = replay
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        assert_eq!(handle.start_idx(), OplogIndex::from_u64(start));
        handles.push(handle);
    }

    // Every receiver stays outstanding until all Starts are registered. Host readiness must not
    // wait for guest delivery, and reversed Ends must still resolve the correct receivers.
    for (handle, (end, marker, nanos)) in
        handles
            .into_iter()
            .zip([(7, 8, 41), (6, 9, 73), (5, 10, 109)])
    {
        let Resolution::Completed {
            end_idx,
            response: Some(response),
            delivery_marker,
            tool_contract: None,
        } = replay.await_resolution(handle).await.unwrap()
        else {
            panic!("marked call must resolve before guest delivery");
        };
        assert_eq!(end_idx, OplogIndex::from_u64(end));
        assert_eq!(delivery_marker, Some(OplogIndex::from_u64(marker)));
        let decoded: HostResponse = oplog.download_payload(response).await.unwrap();
        assert_eq!(
            decoded,
            HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp { nanos })
        );
        assert!(replay.last_replayed_index() < OplogIndex::from_u64(8));
    }

    for (start, marker) in [(2, 8), (3, 9), (4, 10)] {
        acknowledge_delivery(&replay, start, marker).await;
    }
    assert!(replay.at_replay_tail());
    assert_eq!(
        *oplog.reads.lock().unwrap(),
        (1..=10).map(OplogIndex::from_u64).collect::<Vec<_>>()
    );
}

#[test]
#[test_r::timeout("60s")]
async fn reversed_completions_need_one_forward_walk_across_batch_boundaries() {
    for count in [1023, 1024, 1025] {
        let starts = 2..=count + 1;
        let mut entries = vec![OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        }];
        entries.extend(starts.clone().map(|_| start_now()));
        entries.extend(starts.clone().rev().map(|start| end_for(start, start)));
        entries.extend(starts.clone().map(delivered_for));
        let expected = (1..=entries.len() as u64)
            .map(OplogIndex::from_u64)
            .collect::<Vec<_>>();
        let (replay, oplog) = replay_state_and_oplog_over(entries).await;
        assert_eq!(*oplog.reads.lock().unwrap(), expected);
        let mut handles = Vec::new();
        for start in starts.clone() {
            let handle = replay
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(handle.start_idx(), OplogIndex::from_u64(start));
            handles.push(handle);
        }
        for (start, handle) in starts.zip(handles) {
            let Resolution::Completed {
                end_idx,
                delivery_marker,
                ..
            } = replay.await_resolution(handle).await.unwrap()
            else {
                panic!("expected marked End")
            };
            assert_eq!(end_idx, OplogIndex::from_u64(2 * count + 3 - start));
            assert_eq!(
                delivery_marker,
                Some(OplogIndex::from_u64(2 * count + start))
            );
            acknowledge_delivery(&replay, start, 2 * count + start).await;
        }
        assert!(replay.at_replay_tail());
        assert_eq!(*oplog.reads.lock().unwrap(), expected);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn marked_external_completion_resolves_across_registration_chunk_boundary() {
    for end_index in [1023, 1024, 1025, 1026, 1027] {
        let oplog = Arc::new(InMemoryOplog::new());
        let payload_id = PayloadId::new();
        let hash = vec![1; 16];
        let response = HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp {
            nanos: 73,
        });
        oplog.external_payloads.lock().await.push((
            payload_id.clone(),
            hash.clone(),
            serialize(&response).unwrap(),
        ));
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
        ];
        entries.extend((3..end_index).map(|_| remove_retry_policy()));
        entries.extend([
            OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::from_u64(2),
                response: Some(OplogPayload::External {
                    payload_id,
                    md5_hash: hash,
                    cached: None,
                }),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: None,
            },
            delivered_for(2),
        ]);
        *oplog.entries.lock().unwrap() = entries;
        let replay = test_replay_state(
            test_agent_id(),
            oplog.clone(),
            DeletedRegions::default(),
            None,
        )
        .await
        .unwrap();

        let handle = replay
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));
        let Resolution::Completed {
            end_idx,
            response: Some(payload),
            delivery_marker,
            tool_contract: None,
        } = replay.await_resolution(handle).await.unwrap()
        else {
            panic!("marked external response must resolve before the intervening operations");
        };
        assert_eq!(end_idx, OplogIndex::from_u64(end_index));
        assert_eq!(delivery_marker, Some(OplogIndex::from_u64(end_index + 1)));
        assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(2));
        assert_eq!(oplog.payload_downloads.load(Ordering::Relaxed), 0);
        let decoded: HostResponse = oplog.download_payload(payload).await.unwrap();
        assert_eq!(decoded, response);
        assert_eq!(oplog.payload_downloads.load(Ordering::Relaxed), 1);

        for index in 3..end_index {
            let (actual_index, entry) = replay.get_oplog_entry(None).await.unwrap();
            assert_eq!(actual_index, OplogIndex::from_u64(index));
            assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
        }
        acknowledge_delivery(&replay, 2, end_index + 1).await;
        assert!(replay.at_replay_tail());
        assert_eq!(
            *oplog.reads.lock().unwrap(),
            (1..=end_index + 1)
                .map(OplogIndex::from_u64)
                .collect::<Vec<_>>()
        );
    }
}
