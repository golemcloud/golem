use super::*;
use golem_test_framework::dsl::within;
use golem_test_framework::oplog::OplogView;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::AsyncReadExt;

/// How long the test waits for the guest to connect to the silent peer.
const GUEST_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the test waits for each later step of the guest: returning from `ready`, closing
/// the socket, and the cleanup after a failure.
const GUEST_STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
#[timeout("2m")]
async fn durable_p2_ready_is_nonblocking_on_silent_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    silent_tcp_ready(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[timeout("2m")]
async fn ephemeral_p2_ready_is_nonblocking_on_silent_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    silent_tcp_ready(last_unique_id, deps, host_api_tests, false).await
}

async fn silent_tcp_ready(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    durable: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = if durable {
        agent_key!("Networking", "p2-ready-silent-peer")
    } else {
        agent_key!("EphemeralNetworking", "p2-ready-silent-peer")
    };
    let key = IdempotencyKey::fresh();
    let id = if durable {
        crate::agent::keyed_agent_id(component.environment_id, &name)
    } else {
        crate::agent::ephemeral_agent_id(
            &executor,
            component.environment_id,
            &name,
            &key,
            "tcp_input_ready_p2",
        )
    }
    .agent_id;
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "tcp_input_ready_p2",
                    data_value!(port),
                )
                .await
        }
    });
    let result = async {
        let (mut peer, _) =
            within(GUEST_CONNECTION_TIMEOUT, "guest connection", listener.accept()).await??;
        // The peer remains open and writes nothing until the guest has returned.
        let result = within(
            GUEST_STEP_TIMEOUT,
            "ready must return without peer readiness",
            &mut invocation,
        )
        .await???
        .into_typed::<Result<bool, String>>()?;
        assert_eq!(result, Ok(false));
        let mut byte = [0];
        assert_eq!(
            within(
                GUEST_STEP_TIMEOUT,
                "the guest to close the socket",
                peer.read(&mut byte)
            )
            .await??,
            0,
            "guest closes the socket without sending data"
        );
        executor.commit_oplog(&id).await?;
        let entries = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        let ready_starts = entries.starts_of("io::poll::pollable::ready");
        assert_eq!(ready_starts.len(), 1, "{entries:#?}");
        let ready_start = ready_starts[0].oplog_index;
        let ready_call = entries.call(ready_start);
        assert_eq!(ready_call.ends.len(), 1, "ready commits one End");
        assert!(
            ready_call.cancellations.is_empty(),
            "ready is not cancelled: {ready_call:#?}"
        );
        assert_eq!(
            count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL),
            (2, 2),
            "constructor and method each complete once"
        );
        info!(durable, %ready_start, "P2 ready returned false and committed End while the peer sent no data");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    // Dropping the peer releases an unexpectedly blocked input wait before stopping the worker.
    drop(listener);
    if result.is_err() {
        let _ = within(
            GUEST_STEP_TIMEOUT,
            "the interrupt of the agent",
            executor.interrupt(&owned),
        )
        .await;
        if !invocation.is_finished() {
            let _ = within(
                GUEST_STEP_TIMEOUT,
                "the interrupted invocation",
                &mut invocation,
            )
            .await;
        }
    }
    result
}
