use super::*;
use crate::durable_host::durable_stream::tests::{TestOplog, identity};
use crate::services::activity::spawn_with_activity;
use std::sync::atomic::{AtomicBool, Ordering};
use test_r::test;

async fn load() -> LoadResult {
    let identity = identity();
    DurableStreamStore::load(
        Arc::new(TestOplog::default()),
        identity.environment_id,
        identity.agent_id,
        identity.fingerprint,
        None,
    )
    .await
}

fn unused_commit() -> DurableStreamCommit {
    Arc::new(|_| Box::pin(async { panic!("healthy or initial load must not recovery-flush") }))
}

#[test]
#[test_r::timeout("10s")]
async fn projection_drain_observes_poison_after_initial_load() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let projection = slot.retain_projection().unwrap();
    let (release, released) = tokio::sync::oneshot::channel();
    let mut started = Box::pin(slot.changed().notified());
    started.as_mut().enable();
    let loading = tokio::spawn({
        let slot = slot.clone();
        async move {
            slot.get_or_load(unused_commit(), || async move {
                released.await.unwrap();
                load().await
            })
            .await
        }
    });
    started.await;
    slot.close_projection_admission();
    let cancelled = tokio_util::sync::CancellationToken::new();
    let mut drainage = Box::pin(slot.wait_for_projections(&cancelled));
    assert!(futures::poll!(&mut drainage).is_pending());
    release.send(()).unwrap();
    let producer = loading.await.unwrap().unwrap();
    producer.poison();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), drainage)
            .await
            .is_ok(),
        "producer poison must end projection drainage even when loading finished after drainage began"
    );
    drop(projection);
}

#[test]
#[test_r::timeout("10s")]
async fn admitted_projection_outlives_normal_stop_but_not_revocation() {
    for ending in ["release", "escalation", "poison", "shutdown"] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
        let projection = slot.retain_projection().unwrap();
        let transferred = projection.clone();
        slot.close_projection_admission();
        assert!(matches!(
            slot.retain_projection(),
            Err(StreamStoreError::RecoveryRequired)
        ));
        assert!(!slot.try_retire_quiescent());
        let cancelled = tokio_util::sync::CancellationToken::new();
        let mut drainage = Box::pin(slot.wait_for_projections(&cancelled));
        assert!(futures::poll!(&mut drainage).is_pending());
        drop(projection);
        assert!(futures::poll!(&mut drainage).is_pending());
        producer.ensure_healthy().unwrap();
        let shutdown = if ending == "shutdown" {
            Some(slot.shutdown())
        } else {
            None
        };
        match ending {
            "release" => drop(transferred),
            "escalation" => cancelled.cancel(),
            "poison" => producer.poison(),
            "shutdown" => {}
            _ => unreachable!(),
        }
        drainage.await;
        if let Some(shutdown) = shutdown {
            shutdown.await.unwrap();
        }
        if matches!(ending, "release" | "escalation") {
            producer.ensure_healthy().unwrap();
        } else {
            assert!(matches!(
                producer.ensure_healthy(),
                Err(StreamStoreError::RecoveryRequired)
            ));
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn first_load_and_retirement_wake_parked_recovery() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let mut changed = Box::pin(slot.changed().notified());
    changed.as_mut().enable();
    assert!(!slot.has_history());
    let (release, released) = tokio::sync::oneshot::channel();
    let loading = tokio::spawn({
        let slot = slot.clone();
        async move {
            slot.get_or_load(unused_commit(), || async move {
                released.await.unwrap();
                load().await
            })
            .await
        }
    });
    changed.await;
    assert!(slot.has_history());
    assert!(!loading.is_finished());
    release.send(()).unwrap();
    loading.await.unwrap().unwrap();

    let mut changed = Box::pin(slot.changed().notified());
    changed.as_mut().enable();
    assert!(slot.try_retire_quiescent());
    changed.await;
    assert!(slot.is_retired());
}

#[test]
#[test_r::timeout("10s")]
async fn nested_lookup_does_not_wait_for_its_own_activity_to_drain() {
    for external_reload in [false, true] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
        let mut reload = None;
        let result = producer
            .with_metadata_activity(async {
                let nested = slot.get_or_load(unused_commit(), load).await.unwrap();
                assert!(Arc::ptr_eq(&nested, &producer));
                producer.poison();
                if external_reload {
                    let other = slot.clone();
                    let (started, ready) = tokio::sync::oneshot::channel();
                    reload = Some(tokio::spawn(async move {
                        let mut loading =
                            Box::pin(other.get_or_load(Arc::new(|_| Box::pin(async {})), load));
                        assert!(futures::poll!(loading.as_mut()).is_pending());
                        started.send(()).unwrap();
                        loading.await
                    }));
                    ready.await.unwrap();
                }
                let nested = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    slot.get_or_load(unused_commit(), load),
                )
                .await
                .expect("nested lookup waited for its own producer activity");
                assert!(matches!(nested, Err(StreamStoreError::RecoveryRequired)));
            })
            .await;
        assert!(matches!(result, Err(StreamStoreError::RecoveryRequired)));
        if let Some(reload) = reload {
            let replacement = reload.await.unwrap().unwrap();
            assert!(!Arc::ptr_eq(&replacement, &producer));
        } else {
            let replacement = slot
                .get_or_load(Arc::new(|_| Box::pin(async {})), load)
                .await
                .unwrap();
            assert!(!Arc::ptr_eq(&replacement, &producer));
        }
    }
}

#[test]
async fn ephemeral_archive_waits_for_every_response_reader() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
    let projection = slot.retain_projection().unwrap();
    let response = slot.retain_response().unwrap();
    let reader = response.clone();
    let mut archive = Box::pin(slot.wait_for_responses_and_fence());
    assert!(futures::poll!(archive.as_mut()).is_pending());
    assert!(!slot.try_retire_quiescent());
    producer.ensure_healthy().unwrap();
    drop(response);
    assert!(futures::poll!(archive.as_mut()).is_pending());
    let second_response = slot
        .retain_response_or_wait_for_archive()
        .await
        .unwrap()
        .unwrap();
    drop(reader);
    assert!(futures::poll!(archive.as_mut()).is_pending());
    drop(second_response);
    assert!(futures::poll!(archive.as_mut()).is_pending());
    producer.ensure_healthy().unwrap();
    drop(projection);
    let archival = archive.await.unwrap();
    assert!(producer.ensure_healthy().is_err());
    assert!(slot.retain_response().is_err());
    let mut response = Box::pin(slot.retain_response_or_wait_for_archive());
    assert!(futures::poll!(response.as_mut()).is_pending());
    archival.send_replace(Some(Ok(())));
    assert!(response.await.unwrap().is_none());
    // The old owner remains fenced even after a replacement may be resolved.
    assert!(slot.retain_response().is_err());
    assert!(producer.ensure_healthy().is_err());
}

#[test]
async fn failed_or_aborted_ephemeral_archive_rejects_response_admission() {
    for abort in [false, true] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        let archival = slot.wait_for_responses_and_fence().await.unwrap();
        let mut response = Box::pin(slot.retain_response_or_wait_for_archive());
        assert!(futures::poll!(response.as_mut()).is_pending());
        if !abort {
            archival.send_replace(Some(Err(StreamStoreError::Oplog(
                "archive failed".to_string(),
            ))));
        }
        drop(archival);
        assert!(response.await.is_err());
    }
}

#[test]
async fn explicit_retirement_does_not_wait_for_ephemeral_responses() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
    let _response = slot.retain_response().unwrap();
    let mut archive = Box::pin(slot.wait_for_responses_and_fence());
    assert!(futures::poll!(archive.as_mut()).is_pending());
    slot.fence();
    assert!(archive.await.is_none());
    let error = match slot.retain_response_or_wait_for_archive().await {
        Err(error) => error,
        Ok(_) => panic!("explicit retirement admitted a response"),
    };
    assert_eq!(
        crate::services::rpc::DurableStreamRemoteError::from_producer(
            error,
            WorkerExecutorError::runtime
        ),
        crate::services::rpc::DurableStreamRemoteError::Unavailable,
    );
    assert!(producer.ensure_healthy().is_err());
    assert!(slot.retain_response().is_err());
    slot.shutdown().await.unwrap();
}

#[test]
async fn cancelling_an_admitted_response_releases_normal_archival() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let response = slot.retain_response().unwrap();
    let operation = tokio::spawn(async move {
        let _response = response;
        futures::future::pending::<()>().await;
    });
    let mut archive = Box::pin(slot.wait_for_responses_and_fence());
    assert!(futures::poll!(archive.as_mut()).is_pending());

    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    assert!(archive.await.is_some());
}

#[test]
#[test_r::timeout("10s")]
async fn executor_shutdown_drains_deferred_ephemeral_archive() {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let loops = crate::services::active_agents::InvocationLoops::new(shutdown.clone());
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
    let _response = slot.retain_response().unwrap();
    let archive_slot = slot.clone();
    let shutdown_slot = slot.clone();
    loops.spawn(
        async move {
            archive_slot.wait_for_responses_and_fence().await;
        },
        move || {
            let drain = shutdown_slot.shutdown();
            Box::pin(async move { drain.await.unwrap() })
        },
    );
    shutdown.cancel();
    loops.wait_for_exit().await.unwrap();
    assert!(producer.ensure_healthy().is_err());
    assert!(slot.retain_response().is_err());
}

#[test]
async fn shutdown_fences_empty_and_idle_slots_without_flushing_buffered_entries() {
    use crate::services::oplog::{CommitLevel, Oplog};
    use golem_common::model::oplog::OplogEntry;

    for initialized in [false, true] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        let oplog = Arc::new(TestOplog::default());
        if initialized {
            let identity = identity();
            let source = oplog.clone();
            slot.get_or_load(unused_commit(), move || async move {
                DurableStreamStore::load(
                    source,
                    identity.environment_id,
                    identity.agent_id,
                    identity.fingerprint,
                    None,
                )
                .await
            })
            .await
            .unwrap();
        }
        oplog.add(OplogEntry::suspend()).await.unwrap();
        let shutdown = slot.shutdown();
        assert!(slot.is_retired());
        shutdown.await.unwrap();
        slot.retire(unused_commit()).await.unwrap();
        assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap().len(), 1);
    }
}

#[test]
#[test_r::timeout("10s")]
async fn shutdown_waits_for_admitted_commit_tail_after_cancelled_waiter() {
    use crate::durable_host::durable_stream::tests::registration;
    use crate::services::oplog::{CommitLevel, Oplog};
    use golem_common::base_model::durable_stream::{
        StreamRegistrationCoordinate, StreamRootKind, StreamSourceKind,
    };

    let slot = Arc::new(DurableStreamProducerSlot::default());
    let identity = identity();
    let request = registration(
        &identity,
        StreamRegistrationCoordinate::Root {
            invocation_id: identity.invocation.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: vec![],
        },
        StreamSourceKind::InvocationOutput,
    );
    let oplog = Arc::new(TestOplog::default());
    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let commit: DurableStreamCommit = {
        let oplog = oplog.clone();
        let reached = reached.clone();
        let release = release.clone();
        Arc::new(move |receipt| {
            let oplog = oplog.clone();
            let reached = reached.clone();
            let release = release.clone();
            Box::pin(async move {
                oplog.commit(CommitLevel::Always).await.unwrap();
                receipt.unwrap().send(Ok(())).unwrap();
                reached.notify_one();
                release.acquire().await.unwrap().forget();
            })
        })
    };
    let producer = slot
        .get_or_load(unused_commit(), move || async move {
            DurableStreamStore::load_with_commit(
                oplog,
                identity.environment_id,
                identity.agent_id,
                identity.fingerprint,
                None,
                commit,
            )
            .await
        })
        .await
        .unwrap();
    let mut append = Box::pin(producer.register(None, request));
    assert!(futures::poll!(append.as_mut()).is_pending());
    reached.notified().await;
    drop(append);
    drop(slot.shutdown());
    assert_eq!(
        producer.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    );
    let mut shutdown = Box::pin(slot.shutdown());
    assert!(futures::poll!(shutdown.as_mut()).is_pending());
    release.add_permits(1);
    shutdown.await.unwrap();
    assert!(slot.try_retire_quiescent());
}

#[test]
#[test_r::timeout("10s")]
async fn forced_retirement_wins_initial_and_recovery_publication_after_metadata_drains() {
    for recovering in [false, true] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        if recovering {
            slot.get_or_load(unused_commit(), load)
                .await
                .unwrap()
                .poison();
        }
        let producer = load().await.unwrap();
        let unpublished = producer.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let mut loading = Box::pin(slot.get_or_load(
            Arc::new(|_| Box::pin(async {})),
            move || async move {
                spawn_with_activity(async move {
                    released.await.unwrap();
                });
                started.send(()).unwrap();
                Ok(producer)
            },
        ));
        assert!(futures::poll!(loading.as_mut()).is_pending());
        ready.await.unwrap();
        let flushed = Arc::new(AtomicBool::new(false));
        let flushed_callback = flushed.clone();
        let first = slot.retire(Arc::new(move |_| {
            let flushed = flushed_callback.clone();
            Box::pin(async move {
                flushed.store(true, Ordering::Release);
            })
        }));
        drop(first);
        assert!(!slot.try_retire_quiescent());
        assert!(matches!(
            slot.get_or_load(unused_commit(), load).await,
            Err(StreamStoreError::RecoveryRequired)
        ));
        let mut retirement = Box::pin(slot.retire(unused_commit()));
        assert!(futures::poll!(retirement.as_mut()).is_pending());
        assert!(!flushed.load(Ordering::Acquire));
        release.send(()).unwrap();
        assert!(matches!(
            loading.await,
            Err(StreamStoreError::RecoveryRequired)
        ));
        retirement.await.unwrap();
        assert!(flushed.load(Ordering::Acquire));
        assert_eq!(
            unpublished.ensure_healthy(),
            Err(StreamStoreError::RecoveryRequired)
        );
        assert!(slot.try_retire_quiescent());
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_retirement_waiter_does_not_cancel_the_final_flush() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let producer = slot.get_or_load(unused_commit(), load).await.unwrap();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let first = slot.retire({
        let release = release.clone();
        let started = started.clone();
        Arc::new(move |_| {
            let release = release.clone();
            let started = started.clone();
            Box::pin(async move {
                started.notify_one();
                release.acquire().await.unwrap().forget();
            })
        })
    });
    assert_eq!(
        producer.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    );
    drop(first);
    started.notified().await;
    assert!(!slot.try_retire_quiescent());
    let mut second = Box::pin(slot.retire(unused_commit()));
    assert!(futures::poll!(second.as_mut()).is_pending());
    release.add_permits(1);
    second.await.unwrap();
    assert!(slot.try_retire_quiescent());
}

#[test]
async fn quiescent_retirement_fences_both_empty_and_loaded_slots() {
    for initialized in [false, true] {
        let slot = Arc::new(DurableStreamProducerSlot::default());
        let previous = if initialized {
            Some(slot.get_or_load(unused_commit(), load).await.unwrap())
        } else {
            None
        };
        assert!(slot.try_retire_quiescent());
        assert!(slot.try_retire_quiescent());
        let result = slot
            .get_or_load(unused_commit(), || async {
                panic!("retired slot must not start loading")
            })
            .await;
        assert!(matches!(result, Err(StreamStoreError::RecoveryRequired)));
        if let Some(previous) = previous {
            assert_eq!(
                previous.ensure_healthy(),
                Err(StreamStoreError::RecoveryRequired)
            );
        }
    }
}

#[test]
async fn failed_initial_load_can_be_retried() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let first = slot
        .get_or_load(unused_commit(), || async {
            Err(StreamStoreError::Oplog(
                "transient metadata lookup failure".to_string(),
            ))
        })
        .await;
    assert!(first.is_err());

    let producer = slot
        .get_or_load(unused_commit(), load)
        .await
        .expect("an initial load failure must not permanently fence the slot");
    assert_eq!(producer.ensure_healthy(), Ok(()));
}

#[test]
async fn failed_recovery_load_keeps_the_owner_fenced() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    slot.get_or_load(unused_commit(), load)
        .await
        .unwrap()
        .poison();

    let first = slot
        .get_or_load(Arc::new(|_| Box::pin(async {})), || async {
            Err(StreamStoreError::Oplog(
                "transient metadata lookup failure".to_string(),
            ))
        })
        .await;
    assert!(first.is_err());

    let retry = slot
        .get_or_load(unused_commit(), || async {
            panic!("a failed recovery must not publish another producer for this owner")
        })
        .await;
    assert_eq!(retry.err(), first.err());
    assert!(!slot.try_retire_quiescent());
}

/// The storage does not answer once while the producer loads. A remote caller waits for the next
/// load only when there is one: a failed reload is final for the owner, so waiting would not end.
#[test]
async fn a_remote_caller_waits_for_a_failed_first_load_but_not_for_a_failed_reload() {
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
    use crate::services::rpc::DurableStreamRemoteError;

    let unanswered = || {
        Err(StreamStoreError::Unreadable(UnreadableOplog::new(
            &identity().agent_id,
            OplogReadError::source_unavailable(OplogReadSource::Primary, "storage unavailable"),
        )))
    };
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let first_load = slot
        .get_or_load(unused_commit(), move || async move { unanswered() })
        .await
        .err()
        .unwrap();
    assert_eq!(
        slot.remote_error(first_load),
        DurableStreamRemoteError::Unavailable
    );

    slot.get_or_load(unused_commit(), load)
        .await
        .unwrap()
        .poison();
    let reload = slot
        .get_or_load(Arc::new(|_| Box::pin(async {})), move || async move {
            unanswered()
        })
        .await
        .err()
        .unwrap();
    let after_reload = slot.get_or_load(unused_commit(), load).await.err().unwrap();
    for error in [reload, after_reload] {
        let error = slot.remote_error(error);
        assert!(
            matches!(
                &error,
                DurableStreamRemoteError::Other(WorkerExecutorError::Runtime { details })
                    if details.contains("storage unavailable")
            ),
            "{error:?}"
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_initial_waiter_does_not_cancel_load_or_detached_metadata() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let producer = load().await.unwrap();
    let expected = producer.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(slot.get_or_load(unused_commit(), move || async move {
        spawn_with_activity(async move {
            released.await.unwrap();
        });
        started.send(()).unwrap();
        Ok(producer)
    }));
    assert!(futures::poll!(first.as_mut()).is_pending());
    ready.await.unwrap();
    assert!(!slot.try_retire_quiescent());
    drop(first);
    let mut joined = Box::pin(slot.get_or_load(unused_commit(), || async {
        panic!("second waiter started another load")
    }));
    assert!(futures::poll!(joined.as_mut()).is_pending());
    assert!(slot.has_history());
    release.send(()).unwrap();
    assert!(Arc::ptr_eq(&joined.await.unwrap(), &expected));
    let cached = slot
        .get_or_load(unused_commit(), || async { panic!("healthy reload") })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&cached, &expected));
}

#[test]
#[test_r::timeout("10s")]
async fn recovery_is_single_flight_and_waits_for_the_full_flush_after_cancellation() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let old = slot.get_or_load(unused_commit(), load).await.unwrap();
    old.poison();
    let flushed = Arc::new(AtomicBool::new(false));
    let (started, ready) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let commit: DurableStreamCommit = {
        let release = release.clone();
        let flushed = flushed.clone();
        Arc::new(move |receipt| {
            assert!(receipt.is_none());
            let release = release.clone();
            let flushed = flushed.clone();
            let started = started.lock().unwrap().take().unwrap();
            Box::pin(async move {
                started.send(()).unwrap();
                release.acquire().await.unwrap().forget();
                flushed.store(true, Ordering::Release);
            })
        })
    };
    let mut first = Box::pin(slot.get_or_load(commit, move || async move {
        assert!(
            flushed.load(Ordering::Acquire),
            "reload before full commit/fold"
        );
        load().await
    }));
    assert!(futures::poll!(first.as_mut()).is_pending());
    ready.await.unwrap();
    assert!(!slot.try_retire_quiescent());
    drop(first);
    let mut second =
        Box::pin(slot.get_or_load(unused_commit(), || async { panic!("duplicate recovery") }));
    assert!(futures::poll!(second.as_mut()).is_pending());
    assert_eq!(
        old.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    );
    release.add_permits(1);
    let replacement = second.await.unwrap();
    assert!(!Arc::ptr_eq(&replacement, &old));
    assert_eq!(replacement.ensure_healthy(), Ok(()));
    assert_eq!(
        old.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    );
}

#[test]
async fn corrupt_recovery_stays_fenced_without_automatic_retries() {
    let slot = Arc::new(DurableStreamProducerSlot::default());
    let old = slot.get_or_load(unused_commit(), load).await.unwrap();
    old.poison();
    let expected = StreamStoreError::CorruptHistory("invalid batch".to_string());
    assert!(!slot.try_retire_quiescent());
    let error = expected.clone();
    let result = slot
        .get_or_load(Arc::new(|_| Box::pin(async {})), move || async {
            Err(error)
        })
        .await;
    assert!(matches!(result, Err(error) if error == expected));
    assert!(!slot.try_retire_quiescent());
    let result = slot
        .get_or_load(unused_commit(), || async {
            panic!("corrupt recovery was retried")
        })
        .await;
    assert!(matches!(result, Err(error) if error == expected));
    assert_eq!(
        old.ensure_healthy(),
        Err(StreamStoreError::RecoveryRequired)
    );
}

/// A producer request that reads below the retained start, such as a routed attach or a routed
/// source-unavailable overlay of a reader that a record below the start introduced, gives the
/// caller the expired error with the start, not a runtime error. A store that awaits recovery and
/// a read that a later request can repeat are unavailable, so the caller tries again. A corrupt
/// read gives a runtime error with the read error text.
#[test]
fn a_producer_request_keeps_only_the_expired_read_error_typed() {
    use crate::durable_host::durable_stream::StreamStoreError;
    use crate::services::oplog::retention::test_oplog::expired;
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
    use crate::services::rpc::DurableStreamRemoteError;

    let agent_id = identity().agent_id;
    let producer_error =
        |error| DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime);
    assert_eq!(
        producer_error(StreamStoreError::Unreadable(UnreadableOplog::new(
            &agent_id,
            expired(4)
        ))),
        DurableStreamRemoteError::Other(WorkerExecutorError::oplog_expired(
            agent_id,
            OplogIndex::from_u64(4)
        ))
    );
    assert_eq!(
        producer_error(StreamStoreError::RecoveryRequired),
        DurableStreamRemoteError::Unavailable
    );
    assert_eq!(
        producer_error(StreamStoreError::InvalidHandle),
        DurableStreamRemoteError::Other(WorkerExecutorError::runtime(
            StreamStoreError::InvalidHandle.to_string()
        ))
    );
    assert_eq!(
        producer_error(StreamStoreError::Unreadable(UnreadableOplog::new(
            &agent_id,
            OplogReadError::source_unavailable(OplogReadSource::Primary, "storage unavailable"),
        ))),
        DurableStreamRemoteError::Unavailable
    );
    let corrupt = StreamStoreError::Unreadable(UnreadableOplog::new(
        &agent_id,
        OplogReadError::corruption(OplogReadSource::Primary, "corrupt entry"),
    ));
    let expected = WorkerExecutorError::runtime(corrupt.to_string());
    assert_eq!(
        producer_error(corrupt),
        DurableStreamRemoteError::Other(expected)
    );
}
