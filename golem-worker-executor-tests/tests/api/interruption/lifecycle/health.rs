use super::*;
use golem_common::model::InterruptKind;
use golem_common::model::Timestamp;
use golem_common::model::agent::{AgentMode, InvocationFreshnessDisposition};
use golem_common::model::oplog::AgentError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::UsesAllDeps;
use golem_worker_executor::worker::Worker;
use golem_worker_executor_test_utils::assert_worker_error;
use golem_worker_executor_test_utils::callers;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The reason of a stop because the registry policy could not be refreshed.
const ENFORCEMENT_UNAVAILABLE: &str =
    "Monthly enforcement unavailable: Registry resource policy could not be refreshed";

#[test]
#[timeout("2m")]
async fn unavailable_registry_policy_stops_pending_tcp_as_infrastructure_failure_durable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    unavailable_registry_policy_stops_pending_tcp(last_unique_id, deps, host_api_tests, false).await
}

#[test]
#[timeout("2m")]
async fn unavailable_registry_policy_stops_pending_tcp_as_infrastructure_failure_ephemeral(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    unavailable_registry_policy_stops_pending_tcp(last_unique_id, deps, host_api_tests, true).await
}

async fn unavailable_registry_policy_stops_pending_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    ephemeral: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut policy = available_quota_policy();
    policy.mode = MonthlyUsageMode::AllowOverage;
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let shutdown = CancellationToken::new();
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        UNBOUNDED_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.agent_sockets.enabled = true;
            config.resource_usage_metering = metering;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let seed_id = executor
        .start_agent(
            &component.id,
            agent_key!("Networking", "policy-health-seed"),
        )
        .await?;
    let seed = executor
        .production_active_agent(&seed_id)
        .await
        .unwrap()
        .primary();
    wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
    let name = if ephemeral {
        agent_key!("EphemeralNetworking", "policy-health")
    } else {
        agent_key!("Networking", "policy-health")
    };
    let key = IdempotencyKey::fresh();
    let id = invocation_agent_id(
        &executor,
        component.environment_id,
        &name,
        !ephemeral,
        &key,
        "tcp_collect_p3",
    );
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let worker = Worker::get_or_create_suspended_with_freshness(
        seed.all(),
        &owned,
        None,
        vec![],
        None,
        None,
        &InvocationContextStack::fresh(),
        callers::anonymous(),
        InvocationFreshnessDisposition::MayExist,
        invocation_create_intent(
            &executor,
            component.id,
            &name,
            !ephemeral,
            &key,
            "tcp_collect_p3",
        ),
        Some(if ephemeral {
            AgentMode::Ephemeral
        } else {
            AgentMode::Durable
        }),
    )
    .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation = tokio::spawn({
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
                    "tcp_collect_p3",
                    data_value!(port),
                )
                .await
        }
    });
    let (mut socket, _) = within(
        GATE_TIMEOUT,
        "the guest's TCP connection",
        listener.accept(),
    )
    .await??;
    registry.mark_monthly_policy_unavailable();
    limits.run_batch_for_test().await;
    let mut byte = [0];
    let closed = within(
        GATE_TIMEOUT,
        "the stopped guest's TCP connection to close",
        socket.read(&mut byte),
    )
    .await?;
    assert!(matches!(closed, Ok(0) | Err(_)));
    wait_unloaded(&worker, "the stopped worker to unload").await?;
    if ephemeral {
        let (executor, owned, context, id) = (&executor, &owned, &context, &id);
        spin_until(
            GATE_TIMEOUT,
            "the ephemeral worker to leave the cache and its oplog layer",
            move || async move {
                if executor.worker_is_cached(owned).await {
                    return Ok(Err("still cached".to_string()));
                }
                let rows = crate::oplog_sweep::ephemeral_layer_rows(deps, context, id).await?;
                Ok(if rows != 0 {
                    Err(format!("{rows} ephemeral layer rows"))
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        assert_eq!(
            executor.get_worker_metadata(owned).await?.status,
            AgentStatus::Failed
        );
    } else {
        worker.join_accepted_stops_for_test().await?;
        worker.retained_cleanup_for_test().await?;
        worker.await_ready_to_process_commands().await?;
    }
    let error = invocation.await?.unwrap_err();
    if ephemeral {
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::EphemeralCannotSuspend(cannot_suspend),
                ..
            } if cannot_suspend.reason == ENFORCEMENT_UNAVAILABLE,
            "the infrastructure failure, not memory exhaustion"
        );
    } else {
        assert_worker_error!(
            error,
            WorkerExecutorError::Runtime { details } if details == ENFORCEMENT_UNAVAILABLE,
            "the infrastructure failure, not memory exhaustion"
        );
    }
    if !ephemeral {
        let cached = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        assert!(Arc::ptr_eq(&cached, &worker));
        registry.restore_monthly_policy(policy);
        limits.run_batch_for_test().await;
        assert_eq!(
            limits
                .initialized_policy_revision_for_test(context.account_id)
                .await,
            Some(registry.current_limits().monthly_policy_revision),
            "the restored policy must be applied before testing cached-Worker recovery"
        );
        let recovery_key = IdempotencyKey::fresh();
        let mut recovered = Box::pin(executor.invoke_and_await_agent_with_key(
            &component,
            &name,
            &recovery_key,
            "tcp_collect_p3",
            data_value!(port),
        ));
        let (mut peer, _) = within(
            GATE_TIMEOUT,
            "the recovered cached Worker to reconnect",
            async {
                tokio::select! {
                    result = &mut recovered => anyhow::bail!(
                        "recovered cached Worker returned before reconnect: {result:?}"
                    ),
                    peer = listener.accept() => Ok(peer?),
                }
            },
        )
        .await??;
        peer.write_all(b"recovered").await?;
        peer.shutdown().await?;
        let output = within(GATE_TIMEOUT, "the recovered invocation's result", recovered).await??;
        assert_eq!(
            output.into_typed::<Result<String, String>>()?,
            Ok("recovered".to_string())
        );
        let cached = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        assert!(Arc::ptr_eq(&cached, &worker));
    }
    shutdown.cancel();
    Ok(())
}

#[cfg(unix)]
mod unix;
