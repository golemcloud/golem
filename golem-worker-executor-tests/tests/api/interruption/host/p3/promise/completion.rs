use super::*;
use test_r::test;

#[test]
#[timeout("2m")]
async fn durable_p3_promise_completion_before_quota_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .configure(|config| config.suspend.wait_suspend_grace = WAIT_SUSPEND_GRACE)
        .start(deps, last_unique_id)
        .await?;
    let executor = &quota.executor;
    let context = &quota.context;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("GolemHostApi", "p3-promise-completion");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id.clone())
        .await
        .unwrap()
        .primary();
    stop_when_idle(&worker, "target idle teardown").await?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&id.agent_id, &key, METHOD)
        .await?;
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!())
                .await
        }
    });
    let result = async {
        let open_id = &id;
        let stored = &stored_key;
        let running = &invocation;
        let original = spin_until(GATE_TIMEOUT, "committed open promise Start", move || async move {
            let entries = executor.committed_oplog(open_id).await?;
            if let Some(record) = history::promise_record(&entries, stored, &open_id.agent_id, false, 0)? {
                return Ok(Ok(record));
            }
            ensure!(!running.is_finished());
            Ok(Err("no open promise wait yet".to_string()))
        })
        .await?;
        let promises = worker.all().promise_service();
        let pending = promises.poll(context.default_environment_id, original.promise.clone()).await?;
        ensure!(!pending.is_ready().await && pending.get().await.is_none());
        ensure!(worker.is_loaded().await);
        ensure!(count_agent_invocation_pair_since(&executor.get_oplog(&id, OplogIndex::INITIAL).await?, OplogIndex::INITIAL) == (2, 1));
        ensure!(!invocation.is_finished());
        let (selected, release) = executor.gate_next_invocation_outcome_append(&id.agent_id).await;
        ensure!(promises.complete(context.default_environment_id, original.promise.clone(), PAYLOAD.to_vec()).await?);
        within(GATE_TIMEOUT, "selected invocation outcome", selected).await??;
        ensure!(pending.is_ready().await && pending.get().await == Some(PAYLOAD.to_vec()));
        ensure!(history::promise_record(&executor.committed_oplog(&id).await?, &stored_key, &id.agent_id, true, 0)? == Some(original.clone()));
        let mut raw = worker.raw_interrupt_for_test();
        let refresh = quota.exhaust().await?;
        let failed_worker = &worker;
        spin_until(GATE_TIMEOUT, "selected owner failure", move || async move {
            Ok(match failed_worker.selected_owner_failure_for_test().await {
                Some(_) => Ok(()),
                None => Err("no owner failure selected yet".to_string()),
            })
        })
        .await?;
        ensure!(!invocation.is_finished());
        // End and delivery were committed before exhaustion. Release the selected
        // invocation result and check it survives the accepted stop. Receive order
        // below does not establish commit/notification versus signal publication order.
        release.send(false).unwrap();
        ensure!(within(GATE_TIMEOUT, "invocation result", &mut invocation).await???.into_typed::<Vec<u8>>()? == PAYLOAD);
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        ensure!(worker.selected_owner_failure_for_test().await == Some(ToolOwnerFailureMetadata::Lifecycle));
        within(GATE_TIMEOUT, "accepted stops", worker.join_accepted_stops_for_test()).await??;
        wait_unloaded(&worker, "completion-first physical unload").await?;
        within(GATE_TIMEOUT, "retained cleanup", worker.retained_cleanup_for_test()).await??;
        refresh.await?;
        ensure!(!worker.is_loaded().await);
        let completed = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(history::promise_record(&completed, &stored_key, &id.agent_id, true, 1)? == Some(original.clone()));
        history::settled(&completed)?;
        history::invocation(&completed, &stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&completed, OplogIndex::INITIAL) == (2, 2));
        let cached = executor.invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!()).await?;
        ensure!(cached.into_typed::<Vec<u8>>()? == PAYLOAD);
        ensure!(!promises.complete(context.default_environment_id, original.promise.clone(), vec![99]).await?, "duplicate completion must not replace payload");
        ensure!(pending.get().await == Some(PAYLOAD.to_vec()));
        info!(%key, ?original,
            "Committed promise result survived later monthly exhaustion with one invocation result");
        Ok::<_, anyhow::Error>(())
    }.await;
    if result.is_err() {
        let _ = tokio::time::timeout(GATE_TIMEOUT, executor.interrupt(&id)).await;
        let _ = tokio::time::timeout(GATE_TIMEOUT, worker.join_accepted_stops_for_test()).await;
        let _ = tokio::time::timeout(GATE_TIMEOUT, worker.retained_cleanup_for_test()).await;
        if !invocation.is_finished()
            && tokio::time::timeout(GATE_TIMEOUT, &mut invocation)
                .await
                .is_err()
        {
            // Only the test's response waiter is aborted, never Worker cleanup.
            invocation.abort();
            let _ = invocation.await;
        }
    }
    result
}
