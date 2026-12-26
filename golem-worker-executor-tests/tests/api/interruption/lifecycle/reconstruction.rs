use super::*;
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until};
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::worker::Worker;
use golem_worker_executor::workerctx::default::Context as WorkerContext;

/// Spins until `worker` has an eviction class: its invocation released the idle permit.
async fn idle_permit_released(worker: &Worker<WorkerContext>) -> anyhow::Result<()> {
    spin_until(
        GATE_TIMEOUT,
        "initial idle permit release",
        move || async move {
            Ok(match worker.eviction_class().await {
                Some(_) => Ok(()),
                None => Err("no eviction class".to_string()),
            })
        },
    )
    .await
}

mod completed_history {
    use super::*;
    use golem_common::model::InterruptKind;
    use golem_common::model::oplog::OplogEntry;
    use golem_test_framework::dsl::{GATE_TIMEOUT, within};
    use golem_worker_executor::services::HasOplog;
    use pretty_assertions::assert_eq;
    use test_r::test;
    use tokio::sync::broadcast::error::TryRecvError;

    #[test]
    #[timeout("60s")]
    async fn memory_quota_stop_is_accepted_during_completed_history_replay(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let policy = available_quota_policy();
        let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
        let shutdown = CancellationToken::new();
        let metering = ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        };
        let limits = ResourceLimitsGrpc::new(
            registry.clone(),
            UNBOUNDED_BATCH_INTERVAL,
            Duration::ZERO,
            metering,
            shutdown.clone(),
        );
        let context = TestContext::new(last_unique_id);
        let executor = start_with_resource_limits_and_configure(
            deps,
            &context,
            limits.clone(),
            Arc::new(move |config| {
                config.resource_usage_metering = metering;
                config.oplog.max_payload_size = 1;
            }),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let name = agent_key!("Counter", "monthly-completed-replay");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let key = IdempotencyKey::fresh();
        let result = executor
            .invoke_and_await_agent_with_key(&component, &name, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?;
        assert_eq!(result, 1);
        let active = executor.production_active_agent(&id).await.unwrap();
        let worker = active.primary();
        idle_permit_released(&worker).await?;
        assert!(worker.is_loaded().await);
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "increment")
            .await?;
        let original_tip = worker.oplog().current_oplog_index().await;
        let original = worker
            .oplog()
            .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
            .await?;
        let original_raw = executor.stored_oplog(&id.agent_id).await;
        let starts = stored_key_starts(&original, &stored_key);
        assert_eq!(starts.len(), 1);
        let finished_index = *original
            .range(starts[0].next()..)
            .find(|(_, e)| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
            .unwrap()
            .0;
        assert_eq!(
            original
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2
        );
        assert_eq!(
            original
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            2
        );
        eprintln!("[monthly-replay] original committed oplog: {original:#?}");
        let (replay_start, replay_finished, payload) =
            completed_invocation_payload(&original, &stored_key)?;
        assert_eq!((replay_start, replay_finished), (starts[0], finished_index));
        let (replay, release_replay) = executor.gate_next_oplog_payload_read(&id.agent_id, payload);
        // The public crash API ignores Idle. Restart the resident Worker through the same stop path.
        worker.set_interrupting(InterruptKind::Restart).await?;
        within(
            GATE_TIMEOUT,
            "completed invocation input acquisition during replay after Restart",
            replay,
        )
        .await??;
        let replay_indices = (replay_start, replay_finished);
        assert_eq!(
            worker.get_initial_worker_metadata().fingerprint,
            fingerprint
        );
        limits.initialize_account(context.account_id).await?;
        eprintln!(
            "[monthly-replay] committed key={key:?}, indices={replay_indices:?}, result={result}, fingerprint={fingerprint:?}"
        );

        let mut raw = worker.raw_interrupt_for_test();
        let mut exhausted = policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        let refresh = tokio::spawn({
            let limits = limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        let monthly = worker.await_interrupt_for_test().await;
        assert!(matches!(monthly, InterruptKind::Suspend(_)));
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            worker
                .oplog()
                .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
                .await?,
            original
        );
        eprintln!("[monthly-replay] accepted={monthly:?}, replay gate still held, receipt pending");
        assert_eq!(
            within(GATE_TIMEOUT, "the raw quota interrupt", raw.recv()).await??,
            monthly
        );
        release_replay.send(()).unwrap();
        within(
            GATE_TIMEOUT,
            "the accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(&worker, "replay stop physical unload").await?;
        worker.retained_cleanup_for_test().await?;
        refresh.await?;
        within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        let stopped = raw_history(&worker).await?.entries;
        assert_eq!(
            worker
                .oplog()
                .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
                .await?,
            original
        );
        assert_eq!(stored_key_starts(&stopped, &stored_key), starts);
        let stopped_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(stopped_raw.len() >= original_raw.len());
        assert_eq!(&stopped_raw[..original_raw.len()], original_raw.as_slice());
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            2
        );
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2
        );
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
                .count(),
            1
        );
        assert!(
            !stopped
                .values()
                .any(|e| matches!(e, OplogEntry::Error { .. } | OplogEntry::Interrupted { .. }))
        );
        eprintln!(
            "[monthly-replay] physical cleanup joined, original history unchanged, one Suspend, no error or duplicate result"
        );

        registry.set_policy(policy);
        limits.run_batch_for_test().await;
        executor.resume(&id, false).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "increment",
                    data_value!()
                )
                .await?
                .into_typed::<u32>()?,
            result
        );
        let new_key = IdempotencyKey::fresh();
        let stored_new_key = executor
            .external_invocation_key(&id.agent_id, &new_key, "increment")
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &new_key,
                    "increment",
                    data_value!()
                )
                .await?
                .into_typed::<u32>()?,
            2
        );
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &new_key,
                    "increment",
                    data_value!()
                )
                .await?
                .into_typed::<u32>()?,
            2
        );
        let recovered = raw_history(&worker).await?.entries;
        assert_eq!(
            worker
                .oplog()
                .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
                .await?,
            original
        );
        assert_eq!(stored_key_starts(&recovered, &stored_key), starts);
        assert_eq!(stored_key_starts(&recovered, &stored_new_key).len(), 1);
        let recovered_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(recovered_raw.len() >= stopped_raw.len());
        assert_eq!(&recovered_raw[..stopped_raw.len()], stopped_raw.as_slice());
        assert_eq!(
            recovered
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            3
        );
        assert_eq!(
            recovered
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            3
        );
        assert_eq!(
            recovered
                .values()
                .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
                .count(),
            1
        );
        assert!(
            !recovered
                .values()
                .any(|e| matches!(e, OplogEntry::Error { .. } | OplogEntry::Interrupted { .. }))
        );
        assert_eq!(
            worker.get_initial_worker_metadata().fingerprint,
            fingerprint
        );
        shutdown.cancel();
        Ok(())
    }
}

mod post_export {
    //! Holds the response body after the guest export returns. Unlike a pending send alone,
    //! the body recorder owns active tracked Store work that must retire before settlement.

    use super::*;
    use golem_common::model::InterruptKind;
    use golem_common::model::oplog::OplogEntry;
    use golem_test_framework::dsl::{GATE_TIMEOUT, poll_until, within};
    use golem_worker_executor::services::HasOplog;
    use golem_worker_executor::services::oplog::CommitLevel;
    use golem_worker_executor::worker::Worker;
    use golem_worker_executor::workerctx::default::Context;
    use pretty_assertions::assert_eq;
    use test_r::test;
    use tokio::sync::broadcast::error::TryRecvError;
    use tokio_util::task::AbortOnDropHandle;

    /// How often `pending_tail` reads the committed oplog again.
    const TAIL_POLL_INTERVAL: Duration = Duration::from_millis(10);
    const CONSUME_BODY_CHUNK: &str = "http::types::response::consume-body-chunk";

    inherit_test_dep!(
        #[tagged_as("http_tests")]
        PrecompiledComponent
    );

    #[test]
    #[timeout("60s")]
    async fn memory_quota_stop_retires_spawned_http_work_without_peer_response(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let quota = QuotaSetup::metering_only(Resource::Memory)
            .policy(available_quota_policy())
            .start(deps, last_unique_id)
            .await?;
        let QuotaHarness {
            context,
            registry,
            limits,
            executor,
            ..
        } = &quota;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (request_entered, request) = tokio::sync::oneshot::channel();
        let (release_response, response) = tokio::sync::oneshot::channel();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_shutdown = CancellationToken::new();
        let _server_shutdown_on_drop = server_shutdown.clone().drop_guard();
        let server = AbortOnDropHandle::new(tokio::spawn({
            let requests = requests.clone();
            let server_shutdown = server_shutdown.clone();
            async move {
                let entered = Arc::new(Mutex::new(Some(request_entered)));
                let response = Arc::new(tokio::sync::Mutex::new(Some(response)));
                let route = Router::new().route(
                    "/spawned",
                    get(move || {
                        let entered = entered.clone();
                        let response = response.clone();
                        let requests = requests.clone();
                        async move {
                            assert_eq!(requests.fetch_add(1, Ordering::SeqCst), 0);
                            entered.lock().unwrap().take().unwrap().send(()).unwrap();
                            let held = response.lock().await.take().unwrap();
                            axum::body::Body::from_stream(futures::stream::once(async move {
                                let _ = held.await;
                                Ok::<_, std::convert::Infallible>("spawned-response")
                            }))
                        }
                    }),
                );
                axum::serve(listener, route)
                    .with_graceful_shutdown(server_shutdown.cancelled_owned())
                    .await
            }
        }));
        let component = quota.store(http_tests).await?;
        let name = agent_key!("HttpClient4");
        let id = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".to_string(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
        let active = executor.production_active_agent(&id).await.unwrap();
        let worker = active.primary();
        idle_permit_released(&worker).await?;
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "get_in_spawned_task_after_return")
            .await?;
        executor
            .invoke_agent_with_key(
                &component,
                &name,
                &key,
                "get_in_spawned_task_after_return",
                data_value!(),
            )
            .await?;
        within(
            GATE_TIMEOUT,
            "spawned HTTP request entered held handler",
            request,
        )
        .await??;
        let (started, finished, chunk) = pending_tail(&worker, &stored_key).await?;
        let prefix = executor.stored_oplog(&id.agent_id).await;
        limits.initialize_account(context.account_id).await?;
        let admitted_revision = registry.current_limits().monthly_policy_revision;
        eprintln!(
            "[monthly-tail] method Start={started}, Finished={finished}, HTTP chunk Start={chunk}, response body held"
        );

        let (selected, release_outcome) = executor
            .gate_next_invocation_outcome_append(&id.agent_id)
            .await;
        let mut raw = worker.raw_interrupt_for_test();
        let mut exhausted = quota.policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        let refresh = tokio::spawn({
            let limits = limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        let cause = worker.await_interrupt_for_test().await;
        assert_eq!(
            limits
                .initialized_policy_revision_for_test(context.account_id)
                .await,
            Some(registry.current_limits().monthly_policy_revision)
        );
        assert!(matches!(cause, InterruptKind::Suspend(_)));
        assert_eq!(
            pending_tail(&worker, &stored_key).await?,
            (started, finished, chunk)
        );
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        eprintln!(
            "[monthly-tail] accepted {cause:?}, peer response and terminal append held, receipt pending"
        );
        assert_eq!(
            within(GATE_TIMEOUT, "the raw quota interrupt", raw.recv()).await??,
            cause
        );
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        let selected = within(
            GATE_TIMEOUT,
            "invocation outcome must be selected without peer response bytes",
            selected,
        )
        .await;
        let _ = release_response.send(());
        selected??;
        release_outcome.send(false).unwrap();
        within(
            GATE_TIMEOUT,
            "accepted stop driver joined",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(&worker, "physical tail cleanup and permit release").await?;
        within(
            GATE_TIMEOUT,
            "retained cleanup",
            worker.retained_cleanup_for_test(),
        )
        .await??;
        within(GATE_TIMEOUT, "the policy refresh", refresh).await??;
        within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let stopped = raw_history(&worker).await?.entries;
        let stopped_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(stopped_raw.len() >= prefix.len());
        assert_eq!(&stopped_raw[..prefix.len()], prefix.as_slice());
        assert!(
            !stopped
                .values()
                .any(|entry| matches!(entry, OplogEntry::Revert { .. }))
        );
        assert_eq!(stored_key_starts(&stopped, &stored_key).len(), 1);
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            2
        );
        // The constructor's result and the method's result, recorded at its export's return.
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2
        );
        assert!(
            !stopped.values().any(|e| matches!(e,
                OplogEntry::AgentInvocationSettled { invocation_id, .. } if invocation_id == &stored_key
            )),
            "the stop retired the drain before it settled"
        );
        assert_eq!(
            stopped
                .values()
                .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
                .count(),
            1
        );
        assert!(
            !stopped
                .values()
                .any(|e| matches!(e, OplogEntry::Error { .. } | OplogEntry::Interrupted { .. }))
        );
        assert_eq!(
            stopped
                .range(started.next()..)
                .filter(|(_, e)| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            vec![finished]
        );
        assert!(
            !stopped
                .range(started.next()..)
                .any(|(_, e)| matches!(e, OplogEntry::Cancelled { .. }))
        );
        assert!(
            !stopped.values().any(|e| matches!(e,
                OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. }
                    if *start_index == chunk
            )),
            "the interrupted body chunk must remain incomplete"
        );
        executor.check_oplog_is_queryable(&id).await?;
        limits.run_batch_for_test().await;
        let usage = registry.applied_memory_byte_nanoseconds();
        assert!(usage > 0);
        assert!(registry.applied_memory_byte_nanoseconds_at_revision(admitted_revision) > 0);
        limits.run_batch_for_test().await;
        assert_eq!(registry.applied_memory_byte_nanoseconds(), usage);
        eprintln!(
            "[monthly-tail] cleanup joined, receipt once, one Suspend, keyed method's drain unsettled, no false HTTP cancellation, tail inactive, permit released, settled byte-nanoseconds={usage}; oplog={stopped:#?}"
        );
        server_shutdown.cancel();
        within(GATE_TIMEOUT, "the HTTP server's shutdown", server).await???;
        Ok(())
    }

    /// Waits for the committed method `Start`, its `Finished` recorded at the export's return,
    /// and the spawned task's open HTTP body chunk `Start` after it, before the invocation
    /// settles.
    async fn pending_tail(
        worker: &Worker<Context>,
        key: &InvocationId,
    ) -> anyhow::Result<(OplogIndex, OplogIndex, OplogIndex)> {
        poll_until(
            GATE_TIMEOUT,
            TAIL_POLL_INTERVAL,
            "committed method Start, its Finished and the HTTP chunk Start, without Settled or HTTP terminal",
            move || async move {
                let oplog = worker.oplog();
                let observed_tip = oplog.current_oplog_index().await;
                oplog.commit(CommitLevel::Always).await?;
                let entries = oplog
                    .read_exact(TEST_READ, OplogIndex::INITIAL, observed_tip.as_u64())
                    .await?;
                let starts = stored_key_starts(&entries, key);
                if let [started] = starts.as_slice() {
                    let finishes = entries
                        .range(started.next()..)
                        .filter_map(|(index, entry)| match entry {
                            OplogEntry::AgentInvocationFinished {
                                invocation_id,
                                awaits_settlement,
                                ..
                            } => {
                                assert_eq!(invocation_id, key);
                                assert!(*awaits_settlement);
                                Some(*index)
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    assert!(!entries.values().any(|entry| matches!(entry,
                        OplogEntry::AgentInvocationSettled { invocation_id, .. } if invocation_id == key
                    )));
                    let chunks = entries
                        .range(started.next()..)
                        .filter_map(|(index, entry)| match entry {
                            OplogEntry::Start { function_name, .. }
                                if function_name.to_string() == CONSUME_BODY_CHUNK =>
                            {
                                Some(*index)
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if let ([finished], [chunk]) = (finishes.as_slice(), chunks.as_slice()) {
                        assert!(
                            finished < chunk,
                            "the result is recorded before the spawned body read"
                        );
                        assert!(!entries.values().any(|entry| matches!(entry,
                            OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. }
                                if start_index == chunk
                        )));
                        return Ok(Ok((*started, *finished, *chunk)));
                    }
                    return Ok(Err(format!(
                        "{} Finished and {} chunk Starts after the method Start",
                        finishes.len(),
                        chunks.len()
                    )));
                }
                Ok(Err(format!("{} method Starts", starts.len())))
            },
        )
        .await
    }
}
