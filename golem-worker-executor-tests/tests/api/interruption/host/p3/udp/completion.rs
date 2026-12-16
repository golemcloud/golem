use super::*;
use test_r::test;

#[test]
#[timeout("2m")]
async fn durable_p3_udp_receive_completion_before_quota_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let executor = &quota.executor;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("Networking", "p3-udp-completion");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id.clone())
        .await
        .unwrap()
        .primary();
    stop_when_idle(&worker, "target idle teardown").await?;
    let reservation = UdpSocket::bind("127.0.0.1:0").await?;
    let address = reservation.local_addr()?;
    let port = address.port();
    drop(reservation);
    let peer = UdpSocket::bind("127.0.0.1:0").await?;
    let ready_port = peer.local_addr()?.port();
    let mut failure_address = None;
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
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    METHOD,
                    data_value!(port, ready_port),
                )
                .await
        }
    });
    let result = async {
        ensure!(ready_address(&peer).await? == address);
        failure_address = Some(address);
        let start = admitted_receive(executor, &id.agent_id).await?;
        let (selected, release) = executor.gate_next_invocation_outcome_append(&id.agent_id).await;
        let sender = UdpSocket::bind("127.0.0.1:0").await?;
        ensure!(sender.send_to(b"completed", address).await? == 9);
        drop(sender);
        within(GATE_TIMEOUT, "selected invocation outcome", selected).await??;
        ensure!(receive_start(&executor.committed_oplog(&id).await?, 1)? == start);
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
        within(GATE_TIMEOUT, "accepted stops", worker.join_accepted_stops_for_test()).await??;
        ensure!(!invocation.is_finished());
        release.send(false).unwrap();
        ensure!(within(GATE_TIMEOUT, "invocation result", &mut invocation).await???.into_typed::<Result<Vec<u8>, String>>()? == Ok(b"completed".to_vec()));
        ensure!(matches!(within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??, InterruptKind::Suspend(_)));
        within(GATE_TIMEOUT, "accepted stops", worker.join_accepted_stops_for_test()).await??;
        wait_unloaded(&worker, "completion-first physical unload").await?;
        within(GATE_TIMEOUT, "retained cleanup", worker.retained_cleanup_for_test()).await??;
        refresh.await?;
        ensure!(!worker.is_loaded().await);
        drop(UdpSocket::bind(address).await?);
        let completed = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(receive_start(&completed, 1)? == start);
        assert_settled_history(&completed)?;
        assert_invocation(&completed, &stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&completed, OplogIndex::INITIAL) == (2, 2));
        let cached = executor.invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(port, ready_port)).await?;
        ensure!(cached.into_typed::<Result<Vec<u8>, String>>()? == Ok(b"completed".to_vec()));
        ensure!(matches!(peer.try_recv_from(&mut [0; 32]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
        info!(%key, %start, datagrams_sent = 1,
            "Native UDP receive End and delivery preceded monthly stop; selected invocation result committed once");
        Ok::<_, anyhow::Error>(())
    }.await;
    if result.is_err() {
        if let Some(address) = failure_address
            && let Ok(sender) = UdpSocket::bind("127.0.0.1:0").await
        {
            let _ = sender.send_to(b"failure-cleanup", address).await;
        }
        let _ = tokio::time::timeout(GATE_TIMEOUT, executor.interrupt(&id)).await;
        let _ = tokio::time::timeout(GATE_TIMEOUT, worker.join_accepted_stops_for_test()).await;
        let _ = tokio::time::timeout(GATE_TIMEOUT, worker.retained_cleanup_for_test()).await;
        if !invocation.is_finished() {
            let _ = tokio::time::timeout(GATE_TIMEOUT, &mut invocation).await;
        }
    }
    result
}
