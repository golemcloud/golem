use super::*;
use crate::api::interruption::support::{QuotaHarness, stop_when_idle, wait_unloaded};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use test_r::test;

macro_rules! completion_case {
    ($name:ident, $operation:ident) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            completion_and_history(last_unique_id, deps, host_api_tests, Operation::$operation)
                .await
        }
    };
}

completion_case!(
    durable_p2_blocking_read_completion_before_stop_and_history_reconstruction,
    Read
);
completion_case!(
    durable_p2_blocking_skip_completion_before_stop_and_history_reconstruction,
    Skip
);
completion_case!(
    durable_p2_blocking_splice_completion_before_stop_and_history_reconstruction,
    Splice
);

/// A Worker whose TCP input completed while its result's append is gated.
struct CompletedInput {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    id: OwnedAgentId,
    worker: Arc<Worker<WorkerContext>>,
    operation: Operation,
    listener: TcpListener,
    port: u16,
    invocation: RequestTask<anyhow::Result<AgentResult>>,
    refresh: RequestTask<()>,
}

async fn completion_and_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    operation: Operation,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("Networking", "p2-input-completion-history");
    let id = quota
        .executor
        .start_agent(&component.id, name.clone())
        .await?;
    wait_for_invocation_pair(&quota.executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = quota
        .executor
        .production_active_agent(&id)
        .await
        .unwrap()
        .primary();
    stop_when_idle(&worker, "target idle teardown").await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let key = IdempotencyKey::fresh();
    let invocation = Some(AbortOnDropHandle::new(tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    operation.method(),
                    data_value!(port),
                )
                .await
        }
    })));
    let mut scenario = CompletedInput {
        quota,
        component,
        name,
        key,
        id,
        worker,
        operation,
        listener,
        port,
        invocation,
        refresh: None,
    };

    let result = async {
        let peer = scenario.complete_before_quota_stop().await?;
        scenario.reconstruct_completed_history(peer).await
    }
    .await;
    let CompletedInput {
        quota,
        id,
        worker,
        listener,
        mut invocation,
        mut refresh,
        ..
    } = scenario;
    drop(listener);
    let result = finish_input_test(
        result,
        &quota.executor,
        &id.agent_id,
        &worker,
        &mut invocation,
        &mut refresh,
    )
    .await;
    drop((invocation, refresh));
    drop(worker);
    drop(quota);
    result
}

impl CompletedInput {
    /// The input completes while the result's append is gated; a quota stop then arrives.
    /// The selected result survives the stop, and the history it leaves is settled.
    async fn complete_before_quota_stop(&mut self) -> anyhow::Result<TcpStream> {
        let operation = self.operation;
        let quota = &self.quota;
        let executor = &quota.executor;
        let worker = &self.worker;
        let (mut peer, _) =
            within(GATE_TIMEOUT, "first TCP connection", self.listener.accept()).await??;
        let (selected, release) = executor
            .gate_next_invocation_outcome_append(&self.id.agent_id)
            .await;
        peer.write_all(b"x").await?;
        if matches!(operation, Operation::Splice) {
            let mut echoed = [0];
            peer.read_exact(&mut echoed).await?;
            ensure!(echoed == *b"x");
        }
        within(GATE_TIMEOUT, "the gated outcome append", selected).await??;
        let setup = input_setup(&executor.committed_oplog(&self.id).await?, operation)?;
        let mut raw = worker.raw_interrupt_for_test();
        let mut exhausted = quota.policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        quota.registry.set_policy(exhausted);
        start_refresh(
            &quota.limits,
            &quota.registry,
            quota.context.account_id,
            &mut self.refresh,
        )
        .await?;
        spin_until(
            GATE_TIMEOUT,
            "the selected owner failure",
            move || async move {
                Ok(match worker.selected_owner_failure_for_test().await {
                    Some(_) => Ok(()),
                    None => Err("no owner failure selected".to_string()),
                })
            },
        )
        .await?;
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        ensure!(!request_is_finished(&self.invocation));
        release.send(false).unwrap();
        operation.assert_result(
            join_request(&mut self.invocation, "invocation result").await??,
            0,
        )?;
        ensure!(matches!(
            within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??,
            InterruptKind::Suspend(_)
        ));
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(worker, "completion-first physical unload").await?;
        within(
            GATE_TIMEOUT,
            "retained cleanup",
            worker.retained_cleanup_for_test(),
        )
        .await??;
        join_request(&mut self.refresh, "stop refresh").await?;
        ensure!(!worker.is_loaded().await);
        let mut byte = [0];
        ensure!(within(GATE_TIMEOUT, "peer closure", peer.read(&mut byte)).await?? == 0);
        let completed = executor.get_oplog(&self.id, OplogIndex::INITIAL).await?;
        ensure!(input_setup(&completed, operation)? == setup);
        ensure!(
            completed.call(setup.1).terminal_count() == 1,
            "the input completed before the stop"
        );
        assert_settled_history(&completed)?;
        ensure!(count_agent_invocation_pair_since(&completed, OplogIndex::INITIAL) == (2, 2));
        let port = self.port;
        operation.assert_result(
            executor
                .invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    operation.method(),
                    data_value!(port),
                )
                .await?,
            0,
        )?;
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "cached lookup must not execute history"
        );
        Ok(peer)
    }

    /// A fresh invocation on the physically unloaded Worker reconstructs completed history.
    /// The recorded connect and input replay from the oplog: the historical peer stays silent
    /// and gets no connection.
    async fn reconstruct_completed_history(&mut self, peer: TcpStream) -> anyhow::Result<()> {
        let operation = self.operation;
        let quota = &self.quota;
        let executor = &quota.executor;
        quota.registry.set_policy(quota.policy.clone());
        start_refresh(
            &quota.limits,
            &quota.registry,
            quota.context.account_id,
            &mut self.refresh,
        )
        .await?;
        join_request(&mut self.refresh, "policy refresh").await?;
        let fresh_key = IdempotencyKey::fresh();
        let port = self.port;
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            operation.method(),
            data_value!(port),
        );
        let listener = &self.listener;
        let peers = async {
            let mut byte = [0];
            let (mut fresh_peer, _) = listener.accept().await?;
            fresh_peer.write_all(b"x").await?;
            if matches!(operation, Operation::Splice) {
                fresh_peer.read_exact(&mut byte).await?;
                ensure!(byte == *b"x");
            }
            ensure!(fresh_peer.read(&mut byte).await? == 0);
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, peers)
        })
        .await??;
        operation.assert_result(fresh, 0)?;
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "exactly two native connections expected"
        );
        let history = executor.get_oplog(&self.id, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        ensure!(
            poll_starts(&history).len() == 2,
            "completed historical connect replays, fresh invocation adds one poll"
        );
        ensure!(
            starts_of(&history, operation.input_function()).len() == 2,
            "replay reads nothing; the fresh invocation reads once"
        );
        assert_settled_history(&history)?;
        info!(?operation, key = %self.key, %fresh_key, connections = 2, peer_bytes = 2,
            "Native input completed before monthly stop; selected result survived; completed TCP history replayed from the oplog before fresh work");
        drop(peer);
        Ok(())
    }
}
