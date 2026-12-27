use super::admission_wait_warns;
use super::component_charge_bytes;
use super::concurrent_agents_scheduler::ConcurrentAgentsScheduler;
use super::concurrent_agents_semaphore::ConcurrentAgentsSemaphore;
use super::is_loaded_idle_filesystem_pressure_candidate;
use crate::services::resource_limits::AtomicResourceEntry;
use golem_common::model::AgentId;
use golem_common::model::account::AccountId;
use std::sync::Arc;
use std::time::Duration;
use test_r::{non_flaky, test, timeout};
use tokio::sync::Barrier;
use uuid::Uuid;

test_r::enable!();

#[test]
#[timeout("10s")]
async fn invocation_shutdown_fences_before_drop_and_waits_for_drain() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    struct DropProbe(Arc<AtomicBool>, Option<oneshot::Sender<bool>>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            let _ = self.1.take().unwrap().send(self.0.load(Ordering::Acquire));
        }
    }

    let shutdown = CancellationToken::new();
    let loops = super::InvocationLoops::new(shutdown.clone());
    let fenced = Arc::new(AtomicBool::new(false));
    let (dropped, was_fenced) = oneshot::channel();
    let probe = DropProbe(fenced.clone(), Some(dropped));
    let (started, running) = oneshot::channel();
    let (release, drain) = oneshot::channel();
    let task = loops.spawn(
        async move {
            let _probe = probe;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        },
        move || {
            fenced.store(true, Ordering::Release);
            Box::pin(async move { drain.await.unwrap() })
        },
    );
    running.await.unwrap();
    shutdown.cancel();
    assert!(was_fenced.await.unwrap());
    assert!(!task.is_finished());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), loops.wait_for_exit())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    task.await.unwrap();
    loops.wait_for_exit().await.unwrap();
}

#[test]
#[timeout("10s")]
async fn executor_shutdown_joins_detached_entity_without_running_finalization() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    struct DropProbe(Arc<AtomicBool>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let shutdown = CancellationToken::new();
    let tasks = super::InvocationLoops::new(shutdown.clone());
    let dropped = Arc::new(AtomicBool::new(false));
    let finalized = Arc::new(AtomicBool::new(false));
    let (started, running) = oneshot::channel();
    let task = tasks.spawn_entity({
        let dropped = dropped.clone();
        let finalized = finalized.clone();
        async move {
            let _probe = DropProbe(dropped);
            started.send(()).unwrap();
            std::future::pending::<()>().await;
            finalized.store(true, Ordering::Release);
        }
    });
    running.await.unwrap();

    shutdown.cancel();
    tasks.wait_for_exit().await.unwrap();

    assert!(dropped.load(Ordering::Acquire));
    assert!(!finalized.load(Ordering::Acquire));
    assert_eq!(task.await.unwrap(), None);
}

#[test]
#[timeout("10s")]
async fn entity_submitted_after_executor_shutdown_is_never_polled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_util::sync::CancellationToken;

    let shutdown = CancellationToken::new();
    let tasks = super::InvocationLoops::new(shutdown.clone());
    let polled = Arc::new(AtomicBool::new(false));
    shutdown.cancel();
    tasks.wait_for_exit().await.unwrap();
    let task = tasks.spawn_entity({
        let polled = polled.clone();
        async move {
            polled.store(true, Ordering::Release);
        }
    });

    assert_eq!(task.await.unwrap(), None);
    assert!(!polled.load(Ordering::Acquire));
}

struct ShutdownDrainProbe {
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    fail_first: bool,
    close_gate: Option<Arc<tokio::sync::Semaphore>>,
    tasks: Option<crate::worker::tasks::WorkerTasks>,
}

impl std::fmt::Debug for ShutdownDrainProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShutdownDrainProbe")
            .field("attempts", &self.attempts)
            .field("fail_first", &self.fail_first)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl crate::services::oplog::Oplog for ShutdownDrainProbe {
    async fn add_atomic_batch(
        &self,
        _: Vec<golem_common::model::oplog::OplogEntry>,
    ) -> Result<
        Vec<(
            golem_common::model::OplogIndex,
            golem_common::model::oplog::OplogEntry,
        )>,
        crate::services::oplog::OplogError,
    > {
        panic!("probe does not accept entries")
    }

    fn executor_shutdown_handle(&self) -> crate::services::oplog::OplogShutdownHandle {
        let attempts = self.attempts.clone();
        let fail_first = self.fail_first;
        let close_gate = self.close_gate.clone();
        crate::services::oplog::OplogShutdownHandle::new(
            || {},
            move || {
                let attempts = attempts.clone();
                let close_gate = close_gate.clone();
                Box::pin(async move {
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if let Some(gate) = close_gate {
                        gate.acquire().await.unwrap().forget();
                    }
                    if fail_first && attempt == 0 {
                        Err("injected shutdown drain failure".to_string())
                    } else {
                        Ok(())
                    }
                })
            },
        )
    }

    fn task_owner(&self) -> Option<&crate::worker::tasks::WorkerTasks> {
        self.tasks.as_ref()
    }

    fn enqueue_add_with_assignment(
        &self,
        _entry: golem_common::model::oplog::OplogEntry,
        _assigned: crate::services::oplog::OplogAssignment,
    ) -> crate::services::oplog::OplogAddReceipt {
        panic!("probe does not accept entries")
    }

    async fn drop_prefix(&self, _: golem_common::model::OplogIndex) -> u64 {
        unimplemented!()
    }

    async fn commit(
        &self,
        _: crate::services::oplog::CommitLevel,
    ) -> Result<
        std::collections::BTreeMap<
            golem_common::model::OplogIndex,
            golem_common::model::oplog::OplogEntry,
        >,
        crate::services::oplog::OplogError,
    > {
        unimplemented!()
    }

    async fn current_oplog_index(&self) -> golem_common::model::OplogIndex {
        unimplemented!()
    }

    async fn last_added_non_hint_entry(&self) -> Option<golem_common::model::OplogIndex> {
        unimplemented!()
    }

    async fn wait_for_replicas(
        &self,
        _: u8,
        _: Duration,
    ) -> Result<bool, crate::services::oplog::OplogError> {
        unimplemented!()
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        _: golem_common::model::OplogIndex,
        _: u64,
    ) -> Result<
        std::collections::BTreeMap<
            golem_common::model::OplogIndex,
            golem_common::model::oplog::OplogEntry,
        >,
        crate::services::oplog::UnreadableOplog,
    > {
        unimplemented!()
    }

    async fn length(&self) -> Result<u64, crate::services::oplog::UnreadableOplog> {
        unimplemented!()
    }

    async fn upload_raw_payload(
        &self,
        _: Vec<u8>,
    ) -> Result<golem_common::model::oplog::RawOplogPayload, String> {
        unimplemented!()
    }

    async fn download_raw_payload(
        &self,
        _: golem_common::model::oplog::PayloadId,
        _: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        unimplemented!()
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        _: Vec<u8>,
        _: crate::services::oplog::ReservedRawStartBuilder,
    ) -> Result<crate::services::oplog::OrderedOplogStart, crate::services::oplog::OplogError> {
        unimplemented!()
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        _: crate::services::oplog::IndexedReservedStartBuilder,
    ) -> Result<crate::services::oplog::OrderedOplogStart, crate::services::oplog::OplogError> {
        unimplemented!()
    }

    fn enqueue_add_pair(
        &self,
        _: golem_common::model::oplog::OplogEntry,
        _: Box<
            dyn FnOnce(golem_common::model::OplogIndex) -> golem_common::model::oplog::OplogEntry
                + Send,
        >,
    ) -> crate::services::oplog::OplogAddPairReceipt {
        unimplemented!()
    }
}

#[test]
#[timeout("10s")]
async fn failed_shutdown_drain_remains_registered_for_retry() {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let tasks = super::InvocationLoops::new(shutdown.clone());
    let oplog = Arc::new(ShutdownDrainProbe {
        attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        fail_first: true,
        close_gate: None,
        tasks: None,
    });
    tasks.register_owner_oplog(oplog.clone());
    shutdown.cancel();

    assert_eq!(
        tasks.wait_for_exit().await,
        Err("injected shutdown drain failure".to_string())
    );
    tasks.wait_for_exit().await.unwrap();
    assert_eq!(oplog.attempts.load(std::sync::atomic::Ordering::Acquire), 2);
}

#[test]
#[timeout("10s")]
async fn concurrent_shutdown_waits_serialize_oplog_close_and_keep_failed_drains_retryable() {
    use std::sync::atomic::Ordering;
    use tokio_util::sync::CancellationToken;

    for fail_first in [false, true] {
        let shutdown = CancellationToken::new();
        let loops = super::InvocationLoops::new(shutdown.clone());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let oplog = Arc::new(ShutdownDrainProbe {
            attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_first,
            close_gate: Some(gate.clone()),
            tasks: Some(crate::worker::tasks::WorkerTasks::default()),
        });
        loops.register_owner_oplog(oplog.clone());
        shutdown.cancel();
        let first = loops.wait_for_exit();
        let second = loops.wait_for_exit();
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(oplog.attempts.load(Ordering::Acquire), 1);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(oplog.attempts.load(Ordering::Acquire), 1);
        gate.add_permits(1);
        assert_eq!(first.await.is_err(), fail_first);
        if fail_first {
            assert!(futures::poll!(&mut second).is_pending());
            assert_eq!(oplog.attempts.load(Ordering::Acquire), 2);
            gate.add_permits(1);
        }
        second.await.unwrap();
        loops.wait_for_exit().await.unwrap();
        assert_eq!(
            oplog.attempts.load(Ordering::Acquire),
            if fail_first { 2 } else { 1 }
        );
    }
}

#[test]
#[timeout("10s")]
async fn shutdown_waits_for_construction_before_draining_registered_oplog() {
    let shutdown = tokio_util::sync::CancellationToken::new();
    let tasks = super::InvocationLoops::new(shutdown.clone());
    let oplog = Arc::new(ShutdownDrainProbe {
        attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        fail_first: false,
        close_gate: None,
        tasks: None,
    });
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    assert!(
        tasks
            .spawn_transaction({
                let tasks = tasks.clone();
                let oplog = oplog.clone();
                async move {
                    entered_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    tasks.register_owner_oplog(oplog);
                }
            })
            .is_some()
    );
    entered_rx.await.unwrap();
    shutdown.cancel();

    let mut wait = Box::pin(tasks.wait_for_exit());
    assert!(futures::poll!(wait.as_mut()).is_pending());
    release_tx.send(()).unwrap();
    wait.await.unwrap();
    assert_eq!(oplog.attempts.load(std::sync::atomic::Ordering::Acquire), 1);
}

#[test]
#[timeout("10s")]
async fn shutdown_stops_worker_roots_before_joining_invocation_cleanup() {
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    let shutdown = tokio_util::sync::CancellationToken::new();
    let loops = super::InvocationLoops::new(shutdown.clone());
    let worker_tasks = crate::worker::tasks::WorkerTasks::default();
    let (root_started_tx, root_started_rx) = tokio::sync::oneshot::channel();
    let (root_dropped_tx, root_dropped_rx) = tokio::sync::oneshot::channel();
    worker_tasks.spawn(async move {
        let _drop_signal = DropSignal(Some(root_dropped_tx));
        root_started_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    root_started_rx.await.unwrap();

    let oplog = Arc::new(ShutdownDrainProbe {
        attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        fail_first: false,
        close_gate: None,
        tasks: Some(worker_tasks.clone()),
    });
    loops.register_owner_oplog(oplog.clone());

    let (invocation_started_tx, invocation_started_rx) = tokio::sync::oneshot::channel();
    let (cleanup_entered_tx, cleanup_entered_rx) = tokio::sync::oneshot::channel();
    let (release_cleanup_tx, release_cleanup_rx) = tokio::sync::oneshot::channel();
    loops.spawn(
        async move {
            invocation_started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        },
        move || {
            Box::pin(async move {
                root_dropped_rx.await.unwrap();
                cleanup_entered_tx.send(()).unwrap();
                release_cleanup_rx.await.unwrap();
            })
        },
    );
    invocation_started_rx.await.unwrap();

    shutdown.cancel();
    let wait = tokio::spawn({
        let loops = loops.clone();
        async move { loops.wait_for_exit().await }
    });
    tokio::time::timeout(Duration::from_secs(1), cleanup_entered_rx)
        .await
        .expect("worker root was not stopped before invocation cleanup")
        .unwrap();
    assert!(!wait.is_finished());
    assert_eq!(oplog.attempts.load(std::sync::atomic::Ordering::Acquire), 0);
    assert_eq!(
        worker_tasks
            .spawn_metadata(async { 42 })
            .expect("metadata remains available during invocation cleanup")
            .await
            .unwrap(),
        42
    );

    release_cleanup_tx.send(()).unwrap();
    wait.await.unwrap().unwrap();
    assert_eq!(oplog.attempts.load(std::sync::atomic::Ordering::Acquire), 1);
}

#[test]
#[timeout("10s")]
async fn transaction_submitted_after_shutdown_is_rejected_without_polling() {
    for drain_first in [false, true] {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let tasks = super::InvocationLoops::new(shutdown.clone());
        shutdown.cancel();
        if drain_first {
            tasks.wait_for_exit().await.unwrap();
        }
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(
            tasks
                .spawn_transaction({
                    let polled = polled.clone();
                    async move {
                        polled.store(true, std::sync::atomic::Ordering::Release);
                    }
                })
                .is_none()
        );
        assert!(!polled.load(std::sync::atomic::Ordering::Acquire));
        tasks.wait_for_exit().await.unwrap();
    }
}

#[test]
#[timeout("10s")]
async fn shutdown_joins_detached_transactions_after_invocation_exit_before_closing_metadata() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    for cancel_token in [false, true] {
        let shutdown = CancellationToken::new();
        let loops = super::InvocationLoops::new(shutdown.clone());
        let worker_tasks = crate::worker::tasks::WorkerTasks::default();
        let oplog = Arc::new(ShutdownDrainProbe {
            attempts: Arc::new(AtomicUsize::new(0)),
            fail_first: false,
            close_gate: None,
            tasks: Some(worker_tasks.clone()),
        });
        loops.register_owner_oplog(oplog.clone());
        let (loop_entered_tx, loop_entered_rx) = oneshot::channel();
        let invocation = loops.spawn(
            async move {
                loop_entered_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            },
            || Box::pin(async {}),
        );
        loop_entered_rx.await.unwrap();
        let (continuation_tx, continuation_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let transaction = loops
            .spawn_transaction({
                let finished = finished.clone();
                async move {
                    invocation.await.unwrap();
                    continuation_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    finished.store(true, Ordering::Release);
                }
            })
            .unwrap();
        drop(transaction);
        if cancel_token {
            shutdown.cancel();
        }

        let mut wait = Box::pin(loops.wait_for_exit());
        assert!(futures::poll!(wait.as_mut()).is_pending());
        continuation_rx.await.unwrap();
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert_eq!(oplog.attempts.load(Ordering::Acquire), 0);
        assert_eq!(
            worker_tasks
                .spawn_metadata(async { 42 })
                .expect("metadata must remain available until the stop continuation finishes")
                .await
                .unwrap(),
            42
        );
        let polled = Arc::new(AtomicBool::new(false));
        assert!(
            loops
                .spawn_transaction({
                    let polled = polled.clone();
                    async move {
                        polled.store(true, Ordering::Release);
                    }
                })
                .is_none()
        );
        assert!(!polled.load(Ordering::Acquire));
        assert!(!finished.load(Ordering::Acquire));

        release_tx.send(()).unwrap();
        wait.await.unwrap();
        assert!(finished.load(Ordering::Acquire));
        assert_eq!(oplog.attempts.load(Ordering::Acquire), 1);
        assert!(worker_tasks.spawn_metadata(async {}).is_err());
    }
}

#[test]
fn filesystem_pressure_eligibility_accepts_only_loaded_idle_agents() {
    assert!(is_loaded_idle_filesystem_pressure_candidate(Some(
        crate::worker::EvictionClass::LoadedIdle
    )));
    assert!(!is_loaded_idle_filesystem_pressure_candidate(Some(
        crate::worker::EvictionClass::WarmRunnable
    )));
    assert!(!is_loaded_idle_filesystem_pressure_candidate(None));
}

fn concurrent_agents_semaphore() -> ConcurrentAgentsSemaphore {
    ConcurrentAgentsSemaphore::new()
}

fn account() -> AccountId {
    AccountId(Uuid::new_v4())
}

fn resource_entry_with_agent_limit(limit: u64) -> Arc<AtomicResourceEntry> {
    Arc::new(AtomicResourceEntry::new(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        limit,
    ))
}

fn unlimited_resource_entry() -> Arc<AtomicResourceEntry> {
    Arc::new(AtomicResourceEntry::new(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
    ))
}

// ---------------------------------------------------------------------------
// ConcurrentAgentsSemaphore
// ---------------------------------------------------------------------------

#[test]
async fn concurrent_agents_acquire_succeeds_when_capacity_available() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, resource_entry_with_agent_limit(3))
        .await;

    let permit = sem.acquire(acc, || async { false }).await;
    drop(permit);
    assert_eq!(sem.available_permits(&acc).await, Some(3));
}

#[test]
async fn concurrent_agents_acquire_panics_for_unregistered_account() {
    let sem = concurrent_agents_semaphore();
    let acc = account();

    let err = match tokio::spawn(async move { sem.acquire(acc, || async { false }).await }).await {
        Ok(_) => panic!("acquire should panic for unregistered account"),
        Err(err) => err,
    };

    assert!(err.is_panic());
}

#[test]
async fn concurrent_agents_try_acquire_now_returns_none_when_at_limit() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, resource_entry_with_agent_limit(1))
        .await;

    let _p = sem.try_acquire_now(acc).await.unwrap(); // exhaust
    let second = sem.try_acquire_now(acc).await;
    assert!(second.is_none());
}

#[test]
async fn concurrent_agents_dropping_permit_returns_slot_to_pool() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, resource_entry_with_agent_limit(1))
        .await;

    {
        let _p = sem.try_acquire_now(acc).await.unwrap();
        assert_eq!(sem.available_permits(&acc).await, Some(0));
    } // permit dropped here

    assert_eq!(sem.available_permits(&acc).await, Some(1));
}

#[test]
async fn concurrent_agents_multiple_permits_consumed_and_returned_independently() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, resource_entry_with_agent_limit(3))
        .await;

    let p1 = sem.try_acquire_now(acc).await.unwrap();
    let p2 = sem.try_acquire_now(acc).await.unwrap();
    assert_eq!(sem.available_permits(&acc).await, Some(1));

    drop(p1);
    assert_eq!(sem.available_permits(&acc).await, Some(2));
    drop(p2);
    assert_eq!(sem.available_permits(&acc).await, Some(3));
}

#[test]
async fn concurrent_agents_different_accounts_are_independent() {
    let sem = concurrent_agents_semaphore();
    let acc1 = account();
    let acc2 = account();
    sem.register_account(acc1, resource_entry_with_agent_limit(1))
        .await;
    sem.register_account(acc2, resource_entry_with_agent_limit(2))
        .await;

    // Exhaust acc1
    let _p1 = sem.try_acquire_now(acc1).await.unwrap();
    assert!(
        sem.try_acquire_now(acc1).await.is_none(),
        "acc1 should be at limit"
    );

    // acc2 is unaffected
    let p2a = sem.try_acquire_now(acc2).await;
    let p2b = sem.try_acquire_now(acc2).await;
    assert!(p2a.is_some(), "acc2 first permit should succeed");
    assert!(p2b.is_some(), "acc2 second permit should succeed");
    assert!(
        sem.try_acquire_now(acc2).await.is_none(),
        "acc2 should now be at limit"
    );
}

#[test]
async fn concurrent_agents_unlimited_acquire_always_succeeds() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, unlimited_resource_entry()).await;

    // Many acquires in a row — none should block or fail.
    for _ in 0..10 {
        let permit = sem.acquire(acc, || async { false }).await;
        drop(permit);
    }
}

#[test]
async fn concurrent_agents_acquire_succeeds_immediately_when_capacity_available() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    sem.register_account(acc, resource_entry_with_agent_limit(2))
        .await;

    let permit = sem.acquire(acc, || async { false }).await;
    assert_eq!(sem.available_permits(&acc).await, Some(1));
    drop(permit);
    assert_eq!(sem.available_permits(&acc).await, Some(2));
}

#[test]
async fn concurrent_agents_acquire_calls_free_up_when_at_limit() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = resource_entry_with_agent_limit(1);
    sem.register_account(acc, entry).await;

    // Exhaust the single slot.
    let held = sem.try_acquire_now(acc).await.unwrap();

    // The free_up closure drops the held permit on the first call, simulating
    // an idle agent being evicted to make room.
    let held_cell = std::sync::Mutex::new(Some(held));
    let freed = sem
        .acquire(acc, || {
            let p = held_cell.lock().unwrap().take();
            async move { p.is_some() }
        })
        .await;

    // We should have the new permit and the pool should be exhausted.
    assert_eq!(sem.available_permits(&acc).await, Some(0));
    drop(freed);
    assert_eq!(sem.available_permits(&acc).await, Some(1));
}

#[test]
async fn concurrent_agents_register_account_is_idempotent() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = resource_entry_with_agent_limit(2);

    sem.register_account(acc, entry.clone()).await;
    sem.register_account(acc, entry.clone()).await; // second call must be a no-op

    // Pool should still be 2, not doubled to 4.
    assert_eq!(sem.available_permits(&acc).await, Some(2));
}

#[test]
async fn concurrent_agents_limit_increase_grows_pool() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = resource_entry_with_agent_limit(2);
    sem.register_account(acc, entry.clone()).await;

    // Exhaust the pool.
    let _p1 = sem.try_acquire_now(acc).await.unwrap();
    let _p2 = sem.try_acquire_now(acc).await.unwrap();
    assert!(
        sem.try_acquire_now(acc).await.is_none(),
        "pool should be exhausted at limit=2"
    );

    // Simulate a plan upgrade via the shared AtomicResourceEntry.
    entry.set_max_concurrent_agents_per_executor(4);

    // The next acquire detects the increase and grows the pool.
    let p3 = sem.try_acquire_now(acc).await;
    let p4 = sem.try_acquire_now(acc).await;
    assert!(
        p3.is_some(),
        "first new slot from plan upgrade should be available"
    );
    assert!(
        p4.is_some(),
        "second new slot from plan upgrade should be available"
    );
    assert!(
        sem.try_acquire_now(acc).await.is_none(),
        "pool should be exhausted at new limit=4"
    );
}

#[test]
async fn concurrent_agents_unlimited_to_limited_transition_allocates_permits() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = unlimited_resource_entry();
    sem.register_account(acc, entry.clone()).await;

    // Unlimited mode should always acquire immediately.
    assert!(sem.try_acquire_now(acc).await.is_some());

    // Downgrade from unlimited to a finite limit.
    entry.set_max_concurrent_agents_per_executor(2);

    // After transition, finite permits must be available.
    let p1 = sem.try_acquire_now(acc).await;
    let p2 = sem.try_acquire_now(acc).await;
    assert!(p1.is_some(), "first finite slot should be available");
    assert!(p2.is_some(), "second finite slot should be available");
    assert!(
        sem.try_acquire_now(acc).await.is_none(),
        "pool should be exhausted at new finite limit"
    );
}

#[test]
async fn concurrent_agents_limit_decrease_shrinks_available_pool() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = resource_entry_with_agent_limit(4);
    sem.register_account(acc, entry.clone()).await;

    // Consume 2 of 4 slots — 2 remain available.
    let _p1 = sem.try_acquire_now(acc).await.unwrap();
    let _p2 = sem.try_acquire_now(acc).await.unwrap();
    assert_eq!(sem.available_permits(&acc).await, Some(2));

    // Simulate a plan downgrade to limit=2 via the shared AtomicResourceEntry.
    entry.set_max_concurrent_agents_per_executor(2);

    // The next acquire detects the decrease and consumes the excess available
    // permits. The 2 running agents keep their held permits.
    let result = sem.try_acquire_now(acc).await;
    // After sync: 2 agents running, new cap=2, so 0 slots remain for new agents.
    assert!(
        result.is_none(),
        "no slots available after downgrade consumed excess permits"
    );
    assert_eq!(sem.available_permits(&acc).await, Some(0));

    // When one of the running agents stops, its permit is returned via Drop.
    drop(_p1);
    assert_eq!(sem.available_permits(&acc).await, Some(1));
}

#[test]
async fn concurrent_agents_limit_decrease_does_not_affect_running_agents() {
    let sem = concurrent_agents_semaphore();
    let acc = account();
    let entry = resource_entry_with_agent_limit(3);
    sem.register_account(acc, entry.clone()).await;

    // All 3 slots consumed by running agents.
    let p1 = sem.try_acquire_now(acc).await.unwrap();
    let p2 = sem.try_acquire_now(acc).await.unwrap();
    let p3 = sem.try_acquire_now(acc).await.unwrap();
    assert_eq!(sem.available_permits(&acc).await, Some(0));

    // Downgrade to limit=1.
    entry.set_max_concurrent_agents_per_executor(1);

    // Sync is triggered on the next try_acquire_now call. No available permits
    // to consume, so nothing changes for the currently running agents.
    let result = sem.try_acquire_now(acc).await;
    assert!(result.is_none(), "no new agents can start at new limit=1");

    // All 3 running agents are still alive — drop them one by one.
    drop(p3);
    drop(p2);
    drop(p1);
    // After all drops the pool reflects returned permits; new starts are gated
    // by new_limit=1 on the next acquire call.
    let new_agent = sem.try_acquire_now(acc).await;
    assert!(
        new_agent.is_some(),
        "one new agent can start within new limit=1"
    );
    assert!(
        sem.try_acquire_now(acc).await.is_none(),
        "second new agent must wait at limit=1"
    );
}

#[test]
async fn concurrent_agents_plan_upgrade_does_not_over_add_under_parallel_acquires() {
    let sem = Arc::new(concurrent_agents_semaphore());
    let acc = account();
    let entry = resource_entry_with_agent_limit(1);
    sem.register_account(acc, entry.clone()).await;

    // Keep one running agent so the upgraded capacity for new acquires is 999.
    let _held = sem.try_acquire_now(acc).await.unwrap();

    entry.set_max_concurrent_agents_per_executor(1000);

    let task_count = 4000;
    let barrier = Arc::new(Barrier::new(task_count + 1));

    let mut tasks = Vec::with_capacity(task_count);
    for _ in 0..task_count {
        let sem = sem.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            sem.try_acquire_now(acc).await
        }));
    }

    barrier.wait().await;

    let mut acquired = Vec::new();
    for task in tasks {
        let permit = task.await.unwrap();
        if let Some(permit) = permit {
            acquired.push(permit);
        }
    }

    assert!(
        acquired.len() <= 999,
        "upgraded capacity is 999 new slots (one already running), but got {}",
        acquired.len()
    );
}

// ---------------------------------------------------------------------------
// ConcurrentAgentsScheduler — fairness tests
// ---------------------------------------------------------------------------

fn agent(name: &str) -> AgentId {
    crate::test_agent_id(name)
}

fn scheduler() -> Arc<ConcurrentAgentsScheduler> {
    Arc::new(ConcurrentAgentsScheduler::new())
}

async fn wait_for_queue_len(sched: &ConcurrentAgentsScheduler, acc: &AccountId, expected: usize) {
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if sched.queue_len(acc).await == Some(expected) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for scheduler queue length");
}

#[test]
async fn scheduler_acquire_panics_for_unregistered_account() {
    let sched = scheduler();
    let acc = account();

    let err = match tokio::spawn(async move { sched.acquire(acc, agent("A")).await }).await {
        Ok(_) => panic!("scheduler acquire should panic for unregistered account"),
        Err(err) => err,
    };

    assert!(err.is_panic());
}

#[test]
#[timeout("5s")]
#[non_flaky(10)]
async fn scheduler_fifo_admission() {
    let sched = scheduler();
    let acc = account();
    sched
        .register_account(acc, resource_entry_with_agent_limit(2))
        .await;

    // A and B acquire first — should succeed immediately.
    let a = sched.acquire(acc, agent("A")).await;
    let b = sched.acquire(acc, agent("B")).await;
    assert_eq!(sched.running_count(&acc).await, Some(2));
    assert_eq!(sched.queue_len(&acc).await, Some(0));

    // C queues first, then D queues behind it.
    let sched2 = sched.clone();
    let acc2 = acc;
    let c_handle = tokio::spawn(async move { sched2.acquire(acc2, agent("C")).await });
    wait_for_queue_len(&sched, &acc, 1).await;

    let sched3 = sched.clone();
    let d_handle = tokio::spawn(async move { sched3.acquire(acc, agent("D")).await });
    wait_for_queue_len(&sched, &acc, 2).await;

    // Drop A => C should get slot.
    drop(a);
    let c = c_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(2));

    // Drop B => D should get slot.
    drop(b);
    let d = d_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(2));
    assert_eq!(sched.queue_len(&acc).await, Some(0));

    drop(c);
    drop(d);
}

#[test]
async fn scheduler_back_of_queue_reentry() {
    let sched = scheduler();
    let acc = account();
    sched
        .register_account(acc, resource_entry_with_agent_limit(1))
        .await;

    // A acquires the single slot.
    let a = sched.acquire(acc, agent("A")).await;
    assert_eq!(sched.running_count(&acc).await, Some(1));

    // B queues first, then C queues behind it.
    let sched2 = sched.clone();
    let b_handle = tokio::spawn(async move { sched2.acquire(acc, agent("B")).await });
    wait_for_queue_len(&sched, &acc, 1).await;

    let sched3 = sched.clone();
    let c_handle = tokio::spawn(async move { sched3.acquire(acc, agent("C")).await });
    wait_for_queue_len(&sched, &acc, 2).await;

    // A finishes and re-requests. It should go to the back of the queue.
    drop(a);

    // B should get the slot first (it was queued before A's re-request).
    let b = b_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(1));

    // Now A re-requests — it should go to the back of the queue behind C.
    let sched4 = sched.clone();
    let a2_handle = tokio::spawn(async move { sched4.acquire(acc, agent("A")).await });
    wait_for_queue_len(&sched, &acc, 2).await;

    // Drop B => C should get next, not A.
    drop(b);
    let c = c_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(1));

    // Drop C => finally A gets the slot.
    drop(c);
    let _a2 = a2_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(1));
    assert_eq!(sched.queue_len(&acc).await, Some(0));
}

#[test]
async fn scheduler_cancelled_waiter_is_skipped() {
    let sched = scheduler();
    let acc = account();
    sched
        .register_account(acc, resource_entry_with_agent_limit(1))
        .await;

    let a = sched.acquire(acc, agent("A")).await;

    // B queues then is cancelled.
    let sched2 = sched.clone();
    let b_handle = tokio::spawn(async move { sched2.acquire(acc, agent("B")).await });
    wait_for_queue_len(&sched, &acc, 1).await;

    // C also queues.
    let sched3 = sched.clone();
    let c_handle = tokio::spawn(async move { sched3.acquire(acc, agent("C")).await });
    wait_for_queue_len(&sched, &acc, 2).await;

    // Cancel B.
    b_handle.abort();
    let err = match b_handle.await {
        Ok(_) => panic!("cancelled waiter should not complete successfully"),
        Err(err) => err,
    };
    assert!(err.is_cancelled());

    // Drop A => scheduler should skip cancelled B and grant C.
    drop(a);
    let _c = c_handle.await.unwrap();
    assert_eq!(sched.running_count(&acc).await, Some(1));
}

#[test]
async fn scheduler_unlimited_bypasses_queue() {
    let sched = scheduler();
    let acc = account();
    sched
        .register_account(acc, unlimited_resource_entry())
        .await;

    // Many concurrent acquires — all should succeed immediately.
    let mut permits = Vec::new();
    for i in 0..20 {
        let p = sched.acquire(acc, agent(&format!("W{i}"))).await;
        permits.push(p);
    }
    // Unlimited accounts bypass the queue — no queueing should happen.
    assert_eq!(sched.queue_len(&acc).await, Some(0));
    drop(permits);
}

#[test]
async fn scheduler_accounts_are_independent() {
    let sched = scheduler();
    let acc1 = account();
    let acc2 = account();
    sched
        .register_account(acc1, resource_entry_with_agent_limit(1))
        .await;
    sched
        .register_account(acc2, resource_entry_with_agent_limit(1))
        .await;

    // Both accounts can have one running agent simultaneously.
    let a1 = sched.acquire(acc1, agent("A1")).await;
    let a2 = sched.acquire(acc2, agent("A2")).await;
    assert_eq!(sched.running_count(&acc1).await, Some(1));
    assert_eq!(sched.running_count(&acc2).await, Some(1));
    drop(a1);
    drop(a2);
}

// ── Component module charge against the admission gate ───────────────────────

mod component_module_charge {
    use super::super::admission::{AdmissionController, AdmissionPolicy, NoEvictionSource};
    use super::super::component_charge::ComponentChargeRegistry;
    use super::super::memory_probe::{MemoryProbe, MemorySnapshot};
    use super::super::{
        ComponentChargeKey, GateChargeSource, HeldComponentCharge,
        acquire_memory_and_component_charge,
    };
    use golem_common::model::component::{ComponentId, ComponentRevision};
    use std::sync::Arc;
    use test_r::test;
    use uuid::Uuid;

    /// Probe reporting a fixed limit and zero resident memory, so the gate's
    /// reservation is driven entirely by what is charged through it.
    #[derive(Debug)]
    struct FixedProbe {
        limit: u64,
    }

    impl MemoryProbe for FixedProbe {
        fn snapshot(&self) -> MemorySnapshot {
            MemorySnapshot {
                limit_bytes: self.limit,
                current_bytes: 0,
            }
        }
    }

    fn key() -> ComponentChargeKey {
        (ComponentId(Uuid::new_v4()), ComponentRevision::INITIAL)
    }

    /// The first worker of a component reserves the module's bytes with the gate,
    /// so admissible headroom drops by the module size before it faults into
    /// memory. A second worker of the same component reserves nothing more, and
    /// the reservation is released only when the last worker unloads.
    #[test]
    async fn module_charge_reserves_with_gate_until_last_worker_unloads() {
        let limit = 1000u64;
        let module_bytes = 200u64;
        let controller = Arc::new(AdmissionController::new(
            Box::new(FixedProbe { limit }),
            AdmissionPolicy { usable_ratio: 1.0 },
        ));
        let registry = ComponentChargeRegistry::new(GateChargeSource {
            admission: Some(controller.clone()),
        });
        let component = key();

        assert_eq!(controller.headroom_bytes(), limit);

        let first = registry.acquire(component, module_bytes).await;
        assert_eq!(
            controller.headroom_bytes(),
            limit - module_bytes,
            "first worker of a component must reserve the module size with the gate"
        );

        let second = registry.acquire(component, module_bytes).await;
        assert_eq!(
            controller.headroom_bytes(),
            limit - module_bytes,
            "a second worker of the same component must not reserve the module again"
        );

        drop(first);
        assert_eq!(
            controller.headroom_bytes(),
            limit - module_bytes,
            "the module stays reserved while any worker of the component is resident"
        );

        drop(second);
        assert_eq!(
            controller.headroom_bytes(),
            limit,
            "the module reservation is released when the last worker unloads"
        );
    }

    /// A `RunningWorker` stores its component charge as
    /// `Box<dyn HeldComponentCharge>` and releases it by dropping that box when
    /// the worker unloads. Dropping the box must still release the module
    /// reservation with the gate, i.e. the concrete charge's release runs through
    /// the trait object exactly as it would for a live worker.
    #[test]
    async fn dropping_boxed_charge_releases_the_reservation() {
        let limit = 1000u64;
        let module_bytes = 200u64;
        let controller = Arc::new(AdmissionController::new(
            Box::new(FixedProbe { limit }),
            AdmissionPolicy { usable_ratio: 1.0 },
        ));
        let registry = ComponentChargeRegistry::new(GateChargeSource {
            admission: Some(controller.clone()),
        });

        let charge = registry.acquire(key(), module_bytes).await;
        // Store it exactly as RunningWorker does.
        let boxed: Box<dyn HeldComponentCharge> = Box::new(charge);
        assert_eq!(controller.headroom_bytes(), limit - module_bytes);

        drop(boxed);
        assert_eq!(
            controller.headroom_bytes(),
            limit,
            "dropping the boxed charge (as on worker unload) must release the reservation"
        );
    }

    /// Starting the first worker of a component must gate its linear memory and
    /// its shared module *together*: if the pair does not fit under the ceiling,
    /// the worker is refused and nothing is reserved.
    ///
    /// Reproduces the over-commit. The production start sequence acquired the
    /// per-worker memory through the gate and then reserved the module as a
    /// committed (ungated) consequence. With memory alone fitting but
    /// memory + module exceeding the ceiling, that admitted the worker and then
    /// pushed the granted total past the ceiling with nothing able to refuse it —
    /// permanently starving later admissions. The combined acquire must instead
    /// reject the first worker, leaving the gate uncorrupted.
    #[test]
    async fn first_worker_memory_and_module_are_gated_together() {
        let limit = 1000u64;
        let memory = 900u64;
        let module = 200u64; // memory + module = 1100 > ceiling
        let controller = Arc::new(AdmissionController::new(
            Box::new(FixedProbe { limit }),
            AdmissionPolicy { usable_ratio: 1.0 },
        ));
        let registry = ComponentChargeRegistry::new(GateChargeSource {
            admission: Some(controller.clone()),
        });
        let component = key();

        let outcome = acquire_memory_and_component_charge(
            &controller,
            &registry,
            &NoEvictionSource,
            memory,
            component,
            module,
        )
        .await;

        assert!(
            outcome.is_none(),
            "first worker whose memory + module exceed the ceiling must be refused"
        );
        assert_eq!(
            controller.headroom_bytes(),
            limit,
            "a refused first-worker start must reserve nothing: not its memory, not its module"
        );
    }

    /// When memory + module fit, the combined acquire succeeds, reserves both,
    /// and dropping the worker's grant releases only its memory while the module
    /// charge persists until the last worker of the component unloads.
    #[test]
    async fn first_worker_combined_acquire_reserves_both_and_releases_correctly() {
        let limit = 1000u64;
        let memory = 600u64;
        let module = 200u64;
        let controller = Arc::new(AdmissionController::new(
            Box::new(FixedProbe { limit }),
            AdmissionPolicy { usable_ratio: 1.0 },
        ));
        let registry = ComponentChargeRegistry::new(GateChargeSource {
            admission: Some(controller.clone()),
        });
        let component = key();

        let (grant, charge) = acquire_memory_and_component_charge(
            &controller,
            &registry,
            &NoEvictionSource,
            memory,
            component,
            module,
        )
        .await
        .expect("memory + module fit, so the combined acquire must succeed");

        assert_eq!(
            controller.headroom_bytes(),
            limit - memory - module,
            "the combined acquire must reserve both the worker memory and the module"
        );

        // A second worker of the same component: memory only, module already held.
        let (grant2, charge2) = acquire_memory_and_component_charge(
            &controller,
            &registry,
            &NoEvictionSource,
            memory.min(limit - memory - module),
            component,
            module,
        )
        .await
        .expect("the second worker only needs to fit its own memory");
        assert_eq!(
            controller.headroom_bytes(),
            limit - memory - module - memory.min(limit - memory - module),
            "the second worker must not reserve the module again"
        );

        drop(grant);
        drop(grant2);
        assert_eq!(
            controller.headroom_bytes(),
            limit - module,
            "dropping the worker grants releases their memory but not the shared module"
        );

        drop(charge);
        assert_eq!(
            controller.headroom_bytes(),
            limit - module,
            "the module stays reserved while any worker of the component holds its charge"
        );
        drop(charge2);
        assert_eq!(
            controller.headroom_bytes(),
            limit,
            "the module reservation is released when the last worker's charge drops"
        );
    }
}

// ── Memory eviction planning credits last-of-component module release ────────
//
// `evict_at_most_memory` stops resident workers oldest-first until it has freed
// `needed_bytes`. The bytes a stop frees are the worker's own linear memory
// *plus*, when it removes the last resident worker of its component, that
// component's shared compiled module (the module charge is released only when
// the last worker of the component unloads). Counting only per-worker memory
// under-counts what a last-of-component stop frees, so the loop keeps scanning
// and over-evicts.
//
// The planner is purely advisory: it decides how many leading candidates the
// eviction loop should *attempt* to stop. It never releases any bytes itself —
// the module charge is released only by `ComponentChargeGuard::drop` when the
// last worker actually unloads, which covers graceful stop, cancel and abort
// uniformly. So an over- or under-prediction here can only make the loop stop
// scanning a little early or late; it can never leak or double-release, and the
// gate re-measures against the probe afterward.
mod memory_eviction_planning {
    use super::super::{EvictionCandidateCost, credit_eviction_stop, plan_memory_eviction_stops};
    use golem_common::model::component::{ComponentId, ComponentRevision};
    use std::collections::HashMap;
    use test_r::test;
    use uuid::Uuid;

    type Key = (ComponentId, ComponentRevision);

    fn component() -> Key {
        (ComponentId(Uuid::new_v4()), ComponentRevision::INITIAL)
    }

    /// A candidate carrying its own memory and its component's module size; the
    /// resident refcount per component is supplied separately (it counts *all*
    /// resident workers of the component, not just the eviction candidates).
    fn candidate(memory: u64, comp: Key, module_bytes: u64) -> EvictionCandidateCost<Key> {
        EvictionCandidateCost {
            memory,
            component: Some(comp),
            module_bytes,
        }
    }

    /// Stopping the sole worker of a component frees its memory *and* its module.
    /// With several such single-worker components queued oldest-first, crediting
    /// the module lets the target be met after fewer stops than counting memory
    /// alone — the over-eviction this fixes.
    #[test]
    fn last_worker_stop_credits_the_module() {
        // Three single-worker components, each memory 100, module 200.
        let comps = [component(), component(), component()];
        let refcounts: HashMap<Key, usize> = comps.iter().map(|c| (*c, 1usize)).collect();
        let candidates: Vec<_> = comps.iter().map(|c| candidate(100, *c, 200)).collect();

        // Need 250. Counting memory + module, the first stop frees 300 >= 250, so
        // exactly ONE stop is planned. Counting memory alone would free only 100
        // per stop and plan three stops — evicting two workers more than needed.
        let stops = plan_memory_eviction_stops(&candidates, &refcounts, 250);
        assert_eq!(
            stops, 1,
            "stopping the last worker of a component frees memory + module; one stop must meet 250 of 300"
        );
    }

    /// The module is credited only to the stop that empties the component. While
    /// another worker of the same component remains, a stop frees memory only.
    #[test]
    fn module_credited_only_to_the_stop_that_empties_the_component() {
        let shared = component();
        let solo = component();
        // Two workers of `shared`, one of `solo`. All three are candidates,
        // oldest-first: the two shared workers, then the solo one.
        let refcounts = HashMap::from([(shared, 2usize), (solo, 1usize)]);
        let candidates = vec![
            candidate(100, shared, 200),
            candidate(100, shared, 200),
            candidate(100, solo, 200),
        ];

        // Need 350.
        //   stop 1 (shared): memory only (one shared worker remains) → 100. total 100
        //   stop 2 (shared): empties shared → memory + module → 300. total 400 >= 350
        // So TWO stops. Counting memory alone: 100, 200, 300 — never reaches 350
        // until all three, planning three stops (one too many).
        let stops = plan_memory_eviction_stops(&candidates, &refcounts, 350);
        assert_eq!(
            stops, 2,
            "the module is credited only when the component's last worker is stopped, meeting 350 in two stops"
        );
    }

    /// A component with a still-resident non-candidate worker never has its
    /// module credited: stopping every candidate of it leaves it non-empty, so
    /// only per-worker memory is freed.
    #[test]
    fn module_not_credited_while_a_non_candidate_worker_remains() {
        let comp = component();
        // Three resident workers, only two are candidates; the third keeps the
        // component resident, so the module is never released by these stops.
        let refcounts = HashMap::from([(comp, 3usize)]);
        let candidates = vec![candidate(100, comp, 200), candidate(100, comp, 200)];

        // Need 250. Each stop frees only 100 of memory; two stops free 200 < 250,
        // and the module is never credited, so all candidates are planned.
        let stops = plan_memory_eviction_stops(&candidates, &refcounts, 250);
        assert_eq!(
            stops, 2,
            "with a non-candidate worker keeping the component resident, the module is not credited"
        );
    }

    /// Stops never exceed the number of candidates, even if the target cannot be
    /// met.
    #[test]
    fn stops_capped_at_candidate_count() {
        let comp = component();
        let refcounts = HashMap::from([(comp, 1usize)]);
        let candidates = vec![candidate(10, comp, 5)];
        let stops = plan_memory_eviction_stops(&candidates, &refcounts, 1_000_000);
        assert_eq!(stops, 1);
    }

    /// A zero target needs no stops.
    #[test]
    fn zero_target_plans_no_stops() {
        let comp = component();
        let refcounts = HashMap::from([(comp, 1usize)]);
        let candidates = vec![candidate(100, comp, 200)];
        assert_eq!(plan_memory_eviction_stops(&candidates, &refcounts, 0), 0);
    }

    /// Stopping the last resident worker of a component frees its linear memory
    /// *and* its shared compiled module. This is the byte total the actual stop
    /// loop must report back to the gate; reporting memory alone here under-counts
    /// reclaimed headroom and drives unnecessary higher-tier evictions.
    #[test]
    fn credit_stop_includes_module_for_last_worker_of_component() {
        let comp = component();
        let mut remaining = HashMap::from([(comp, 1usize)]);
        // Sole resident worker: memory 100, module 200 → frees 300.
        let freed = credit_eviction_stop(&mut remaining, Some(&comp), 100, 200);
        assert_eq!(
            freed, 300,
            "stopping the last worker frees its memory and the component's module"
        );
    }

    /// While another resident worker of the same component remains, a stop frees
    /// only the worker's own linear memory — the shared module stays resident, so
    /// its bytes must not be credited.
    #[test]
    fn credit_stop_excludes_module_while_component_still_resident() {
        let comp = component();
        let mut remaining = HashMap::from([(comp, 2usize)]);
        // First of two workers: memory only.
        let first = credit_eviction_stop(&mut remaining, Some(&comp), 100, 200);
        assert_eq!(
            first, 100,
            "module not freed while a sibling worker remains"
        );
        // Second worker empties the component: memory + module.
        let second = credit_eviction_stop(&mut remaining, Some(&comp), 100, 200);
        assert_eq!(second, 300, "module freed once the last worker is stopped");
    }

    /// A host primary holds no module charge. Stopping it frees only its memory and must not
    /// count as one of the module's holders, or a later stop of a Wasm holder would be credited
    /// the module while another Wasm holder still keeps it resident.
    #[test]
    fn a_host_without_a_module_charge_leaves_the_holder_count_alone() {
        let comp = component();
        // The registry counts only the two Wasm holders; the host has no guard.
        let refcounts = HashMap::from([(comp, 2usize)]);
        let host = EvictionCandidateCost {
            memory: 1,
            component: None,
            module_bytes: 0,
        };
        let candidates = vec![host, candidate(1, comp, 100), candidate(1, comp, 100)];

        // Need 100: the module is freed only by the second Wasm stop, so all three stop.
        let stops = plan_memory_eviction_stops(&candidates, &refcounts, 100);
        assert_eq!(stops, 3);

        let mut remaining = refcounts;
        let freed: Vec<u64> = candidates
            .iter()
            .map(|c| {
                credit_eviction_stop(
                    &mut remaining,
                    c.component.as_ref(),
                    c.memory,
                    c.module_bytes,
                )
            })
            .collect();
        assert_eq!(freed, vec![1, 1, 101]);
    }

    /// The freed total accumulated by crediting each successful stop (the stop
    /// loop's accounting) matches what the planner credited for the same stops,
    /// so the gate sees consistent memory between planning and the value returned
    /// from eviction.
    #[test]
    fn credit_stop_total_matches_plan_accounting() {
        let shared = component();
        let solo = component();
        let refcounts = HashMap::from([(shared, 2usize), (solo, 1usize)]);
        let candidates = vec![
            candidate(100, shared, 200),
            candidate(100, shared, 200),
            candidate(100, solo, 200),
        ];

        // Plan enough to stop all three.
        let planned_stops = plan_memory_eviction_stops(&candidates, &refcounts, 100_000);
        assert_eq!(planned_stops, 3);

        // Replay the same stops through the stop-loop accounting helper.
        let mut remaining = refcounts;
        let mut freed = 0u64;
        for c in candidates.iter().take(planned_stops) {
            freed += credit_eviction_stop(
                &mut remaining,
                c.component.as_ref(),
                c.memory,
                c.module_bytes,
            );
        }
        // 3 * memory(100) + module of shared(200, on the 2nd stop) + module of
        // solo(200) = 300 + 200 + 200 = 700.
        assert_eq!(
            freed, 700,
            "stop-loop freed total credits each worker's memory plus each component's module once"
        );
    }
}

// ── ConcurrentAgentsScheduler — model-based liveness property ────────────────
//
// The scheduler keeps its own `running_count` integer alongside the real tokio
// semaphore permits. The two must stay in lockstep: every increment of
// `running_count` must be matched by exactly one decrement, regardless of how a
// granted slot is disposed of (released by a live worker, or dropped inside a
// cancelled waiter's oneshot channel). If they drift, the scheduler wedges —
// `running_count` sticks at the limit while permits are actually free, and
// every future acquire queues forever. This is the production deadlock the
// property is designed to catch.
//
// The model drives random interleavings of acquire / release / cancel against
// the real scheduler and, after every step, asserts the *liveness* invariant:
// whenever fewer permits are genuinely held than the limit allows and no older
// waiter exists, a fresh acquire must succeed promptly. A leaked `running_count`
// violates this.
mod scheduler_liveness {
    use super::super::concurrent_agents_scheduler::{
        ConcurrentAgentPermit, ConcurrentAgentsScheduler,
    };
    use super::{account, agent, resource_entry_with_agent_limit};
    use proptest::prelude::*;
    use std::sync::Arc;
    use std::time::Duration;
    use test_r::test;
    use tokio::task::JoinHandle;

    /// One step in a randomized scheduler workload.
    #[derive(Debug, Clone)]
    enum Op {
        /// Acquire a permit and hold it (resolves immediately if capacity is
        /// free, otherwise the in-flight acquire is parked in `pending`).
        Acquire,
        /// Release a currently-held permit, if any.
        Release(prop::sample::Index),
        /// Cancel an in-flight (likely queued) acquire, if any. Exercises both
        /// "cancelled while queued" and "cancelled just after being granted".
        CancelPending(prop::sample::Index),
        /// Release a held permit and, in the same step, cancel an in-flight
        /// acquire. This is the deadly race: the released slot may be granted
        /// to the in-flight acquire's oneshot and then the acquire is cancelled
        /// before it can receive it. The slot must still be released.
        ReleaseThenCancel(prop::sample::Index, prop::sample::Index),
    }

    fn arb_ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                3 => Just(Op::Acquire),
                2 => any::<prop::sample::Index>().prop_map(Op::Release),
                2 => any::<prop::sample::Index>().prop_map(Op::CancelPending),
                3 => (any::<prop::sample::Index>(), any::<prop::sample::Index>())
                    .prop_map(|(a, b)| Op::ReleaseThenCancel(a, b)),
            ],
            1..60,
        )
    }

    /// Let any synchronous grant/drain bookkeeping triggered by a release or
    /// cancellation settle before the next observation.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    proptest! {
        // Cap shrink iterations so a failing (buggy) run cannot spend minutes
        // re-running wedging inputs against the overall timeout while shrinking.
        #![proptest_config(ProptestConfig { cases: 128, max_shrink_iters: 64, ..ProptestConfig::default() })]

        /// Liveness: under any interleaving of acquire / release / cancel, the
        /// scheduler never wedges. After each step, if fewer permits are held
        /// than the limit, a fresh acquire must succeed within a short timeout.
        /// At the end, draining all held permits must let the account return to
        /// full capacity.
        #[test]
        fn scheduler_never_wedges_under_churn(
            limit in 1usize..6,
            ops in arb_ops(),
        ) {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_time()
                .build()
                .unwrap();

            rt.block_on(async move {
                // Bound the whole case so a wedge fails fast and deterministically
                // rather than hanging the test suite. A correct scheduler completes
                // a 60-op workload in well under a second; the bug deadlocks here,
                // so a tight bound makes the failure (and any shrinking) quick.
                let outcome = tokio::time::timeout(Duration::from_secs(3), async move {
                    run_workload(limit, ops).await
                })
                .await;

                match outcome {
                    Ok(result) => result,
                    Err(_elapsed) => Err(TestCaseError::fail(
                        "scheduler workload did not complete within the overall timeout — \
                         deadlock (running_count leaked above true occupancy)",
                    )),
                }
            })?;
        }
    }

    /// Drives one randomized workload against a freshly-registered account and
    /// returns `Err` if the liveness invariant is ever violated. Factored out of
    /// the proptest body so the whole run can be wrapped in an overall timeout.
    async fn run_workload(limit: usize, ops: Vec<Op>) -> Result<(), TestCaseError> {
        // Short per-acquire timeout: a wedge must surface quickly, but allow
        // enough slack for genuine multi-thread scheduling jitter.
        const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

        let sched = Arc::new(ConcurrentAgentsScheduler::new());
        let acc = account();
        sched
            .register_account(acc, resource_entry_with_agent_limit(limit as u64))
            .await;

        // Permits we are deliberately holding (count against the limit).
        let mut held: Vec<ConcurrentAgentPermit> = Vec::new();
        // In-flight acquires not yet resolved (queued or just granted).
        let mut pending: Vec<JoinHandle<ConcurrentAgentPermit>> = Vec::new();
        let mut counter = 0usize;

        for op in ops {
            match op {
                Op::Acquire => {
                    counter += 1;
                    let sched = sched.clone();
                    let name = format!("W{counter}");
                    let handle =
                        tokio::spawn(async move { sched.acquire(acc, agent(&name)).await });
                    pending.push(handle);
                }
                Op::Release(idx) => {
                    if !held.is_empty() {
                        let i = idx.index(held.len());
                        drop(held.remove(i));
                    }
                }
                Op::CancelPending(idx) => {
                    if !pending.is_empty() {
                        let i = idx.index(pending.len());
                        pending.remove(i).abort();
                    }
                }
                Op::ReleaseThenCancel(ri, ci) => {
                    if !held.is_empty() {
                        let i = ri.index(held.len());
                        drop(held.remove(i));
                    }
                    if !pending.is_empty() {
                        let i = ci.index(pending.len());
                        pending.remove(i).abort();
                    }
                }
            }

            settle().await;

            // Collect any in-flight acquires that have now resolved into
            // held permits, so `held.len()` reflects true occupancy.
            let mut still_pending = Vec::new();
            for h in pending.drain(..) {
                if h.is_finished() {
                    if let Ok(permit) = h.await {
                        held.push(permit);
                    }
                    // Cancelled/aborted handles are simply dropped.
                } else {
                    still_pending.push(h);
                }
            }
            pending = still_pending;

            // Liveness invariant: with capacity and no older FIFO waiter, a
            // fresh acquire must succeed promptly. A pending waiter has
            // priority over the probe and may legitimately consume the slot.
            if held.len() < limit && pending.is_empty() {
                let probe =
                    tokio::time::timeout(PROBE_TIMEOUT, sched.acquire(acc, agent("probe"))).await;
                prop_assert!(
                    probe.is_ok(),
                    "scheduler wedged: held {} < limit {} but acquire timed out",
                    held.len(),
                    limit,
                );
                // Release the probe immediately.
                drop(probe.ok());
                settle().await;
            }
        }

        // Abort everything still queued, drop all held permits, and
        // confirm the account drains back to full capacity: `limit`
        // fresh acquires must all succeed.
        for h in pending.drain(..) {
            h.abort();
            let _ = h.await;
        }
        held.clear();
        settle().await;

        let mut drained = Vec::new();
        for _ in 0..limit {
            let p = tokio::time::timeout(PROBE_TIMEOUT, sched.acquire(acc, agent("drain"))).await;
            prop_assert!(
                p.is_ok(),
                "scheduler did not return to full capacity after churn",
            );
            drained.push(p.unwrap());
        }
        Ok(())
    }
}

// ── Grant-guard liveness under random churn ──────────────────────────────────
//
// A worker's memory grant is reserved with the admission gate and then owned by
// a guard that lives in one of three places over the worker's lifetime: in the
// in-flight start task (waiting for permits), in the resident worker (started),
// or dropped (the worker exited or its start was cancelled). The liveness
// invariant — mirroring `scheduler_liveness` for the concurrent-agents scheduler
// — is that however the guard travels between those places, the gate's
// accounting stays symmetric: once every guard is gone, admissible headroom
// returns to the full ceiling. A reservation released zero times (leak, the
// cancelled-while-waiting deletion bug) or more than once (double-release) breaks
// it. With a zero-usage probe, headroom is `ceiling - granted`, so the final
// headroom reads the granted total directly.
mod grant_guard_liveness {
    use super::super::admission::{
        AdmissionController, AdmissionPolicy, MemoryGrant, NoEvictionSource,
    };
    use crate::services::active_agents::memory_probe::{MemoryProbe, MemorySnapshot};
    use proptest::prelude::*;
    use std::sync::Arc;
    use std::time::Duration;
    use test_r::test;
    use tokio::task::JoinHandle;

    /// Probe with a fixed limit reporting zero resident usage, so admissible
    /// headroom equals `ceiling - granted` and reads the granted accounting
    /// directly — the quantity a leaked or double-released grant corrupts.
    #[derive(Debug)]
    struct ZeroUsageProbe {
        limit: u64,
    }

    impl MemoryProbe for ZeroUsageProbe {
        fn snapshot(&self) -> MemorySnapshot {
            MemorySnapshot {
                limit_bytes: self.limit,
                current_bytes: 0,
            }
        }
    }

    /// One step in a randomized grant-lifecycle workload.
    #[derive(Debug, Clone)]
    enum Op {
        /// Begin a worker start: spawn a task that acquires a grant of this many
        /// bytes and then parks holding it, as a worker waits for its remaining
        /// permits before becoming resident.
        Start(u64),
        /// A still-in-flight start becomes resident: its task yields the grant
        /// guard, which we keep (the worker is now running).
        Resident(prop::sample::Index),
        /// Cancel a still-in-flight start, as deleting a waiting worker does:
        /// abort the task, dropping the grant guard it held.
        CancelStart(prop::sample::Index),
        /// A resident worker exits: drop its grant guard.
        Exit(prop::sample::Index),
    }

    fn arb_ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                4 => (1u64..50).prop_map(Op::Start),
                2 => any::<prop::sample::Index>().prop_map(Op::Resident),
                3 => any::<prop::sample::Index>().prop_map(Op::CancelStart),
                2 => any::<prop::sample::Index>().prop_map(Op::Exit),
            ],
            1..80,
        )
    }

    /// An in-flight start: the task runs admission, reports the outcome back over
    /// `ready` (the grant on admit, `None` if the gate rejected it), then parks
    /// holding the grant. The driver can take the grant (the worker became
    /// resident) or abort the task (the start was cancelled, dropping any grant
    /// inside the task). The outcome is always reported, so the driver never
    /// blocks waiting on a start that was rejected.
    struct InFlight {
        handle: JoinHandle<()>,
        ready: tokio::sync::oneshot::Receiver<Option<MemoryGrant>>,
    }

    /// Drive one randomized workload and assert headroom recovers to the ceiling
    /// once every grant guard is gone.
    async fn run_workload(limit: u64, ops: Vec<Op>) -> Result<(), TestCaseError> {
        let controller = Arc::new(AdmissionController::new(
            Box::new(ZeroUsageProbe { limit }),
            AdmissionPolicy { usable_ratio: 1.0 },
        ));

        let mut in_flight: Vec<InFlight> = Vec::new();
        let mut resident: Vec<MemoryGrant> = Vec::new();

        for op in ops {
            match op {
                Op::Start(bytes) => {
                    let controller = controller.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let handle = tokio::spawn(async move {
                        // Always report the admission outcome so the driver never
                        // blocks on a start that was rejected. On admit the grant
                        // travels to the driver (held in the channel until taken
                        // as resident or dropped on cancel); on reject we report
                        // `None`.
                        let outcome = controller.admit(bytes, &NoEvictionSource).await;
                        let _ = tx.send(outcome);
                        // Park so the task stays alive until the driver decides
                        // its fate (become resident, or be aborted on cancel).
                        std::future::pending::<()>().await;
                    });
                    in_flight.push(InFlight { handle, ready: rx });
                }
                Op::Resident(idx) => {
                    if !in_flight.is_empty() {
                        let i = idx.index(in_flight.len());
                        let started = in_flight.remove(i);
                        // Becoming resident requires the start to have been
                        // admitted. Take the grant if there is one (worker is now
                        // running); a rejected start cannot become resident and is
                        // simply discarded. Either way abort the parked task.
                        if let Ok(Some(grant)) = started.ready.await {
                            resident.push(grant);
                        }
                        started.handle.abort();
                        let _ = started.handle.await;
                    }
                }
                Op::CancelStart(idx) => {
                    if !in_flight.is_empty() {
                        let i = idx.index(in_flight.len());
                        let started = in_flight.remove(i);
                        // Delete a waiting worker: abort the task and drop the
                        // `InFlight`. Any grant the start acquired is held in
                        // `started.ready`; dropping it returns the reservation,
                        // exactly as aborting a waiting worker mid-flight does.
                        started.handle.abort();
                        let _ = started.handle.await;
                        drop(started.ready);
                    }
                }
                Op::Exit(idx) => {
                    if !resident.is_empty() {
                        let i = idx.index(resident.len());
                        drop(resident.remove(i));
                    }
                }
            }
            // Let acquires/aborts settle so the granted accounting is observable.
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        }

        // Tear everything down: abort remaining starts, drop remaining resident
        // grants. The environment is now empty.
        for started in in_flight.drain(..) {
            started.handle.abort();
            let _ = started.handle.await;
        }
        resident.clear();
        // Let the final drops' releases settle.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let headroom = controller.headroom_bytes();
        prop_assert_eq!(
            headroom,
            limit,
            "headroom did not recover to ceiling {} after all grants were released (got {}); \
             a grant leaked or was double-released across the lifecycle",
            limit,
            headroom
        );

        // And the gate must be live again: a fresh full-ceiling admission fits.
        let readmit = controller.admit(limit, &NoEvictionSource).await;
        prop_assert!(
            readmit.is_some(),
            "gate refused a full-ceiling admission after draining; headroom is wedged"
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, max_shrink_iters: 64, ..ProptestConfig::default() })]

        /// Liveness: under any interleaving of start / become-resident /
        /// cancel-start / exit, once every grant guard is gone the gate's
        /// admissible headroom returns to the full ceiling and admits again. A
        /// grant that leaks on cancellation (or is released twice) breaks this.
        #[test]
        fn grants_never_leak_under_random_churn(
            limit in 200u64..4000,
            ops in arb_ops(),
        ) {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_time()
                .build()
                .unwrap();

            rt.block_on(async move {
                tokio::time::timeout(Duration::from_secs(10), run_workload(limit, ops))
                    .await
                    .unwrap_or_else(|_| Err(TestCaseError::fail(
                        "grant workload did not complete within the timeout",
                    )))
            })?;
        }
    }
}

#[test]
fn component_charge_bytes_scales_the_module_size_by_the_coefficient() {
    [
        (1.0, 4096, 4096),
        (1.5, 1001, 1501),
        (0.0, 4096, 0),
        (0.25, 7, 1),
        (2.0, u64::MAX, u64::MAX),
        (-1.0, 4096, 0),
        (f64::NAN, 4096, 0),
    ]
    .into_iter()
    .for_each(|(coefficient, module_bytes, expected)| {
        assert_eq!(
            component_charge_bytes(coefficient, module_bytes),
            expected,
            "coefficient {coefficient} on {module_bytes} bytes"
        );
    });
}

#[test]
fn admission_wait_warns_once_per_twenty_refusals() {
    let warnings: Vec<u32> = (1..=60)
        .filter(|refusals| admission_wait_warns(*refusals))
        .collect();
    assert_eq!(warnings, vec![20, 40, 60]);
    assert!(!admission_wait_warns(1));
    assert!(!admission_wait_warns(19));
}
