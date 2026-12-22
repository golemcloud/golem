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

use super::*;
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, within};
use pretty_assertions::assert_eq;
use test_r::{test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;

/// How long a test waits for a status that the poll loop reaches soon after the test acts.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a test waits for a status that follows at once from what the test did.
const QUICK_STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a test waits for the guest to log its first call of the poll endpoint.
const FIRST_POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a test waits for the first polls after the guest is ready.
const INITIAL_POLLS_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a test keeps the HTTP server down, which is more than one poll cycle.
const SERVER_DOWN_TIME: Duration = Duration::from_secs(1);

/// How long a test watches an interrupted agent for a resume that must not happen.
const NO_RESUME_WINDOW: Duration = Duration::from_secs(2);

const CALLING_THE_POLL_ENDPOINT: &str = "Calling the poll endpoint\n";
const RECEIVED_INITIAL: &str = "Received initial\n";
const RECEIVED_FIRST: &str = "Received first\n";
const POLL_LOOP_FINISHED: &str = "Poll loop finished\n";

/// A `/poll` endpoint on a [`LocalHttpServer`] that answers every request with the body the
/// test set last.
struct PollEndpoint {
    response: Arc<Mutex<String>>,
    server: LocalHttpServer,
}

impl PollEndpoint {
    async fn serve(initial: &str) -> anyhow::Result<Self> {
        let response = Arc::new(Mutex::new(initial.to_string()));
        let body = response.clone();
        let route = Router::new().route(
            "/poll",
            get(move || async move {
                let current = body.lock().unwrap();
                current.clone()
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self { response, server })
    }

    fn set(&self, body: &str) {
        *self.response.lock().unwrap() = body.to_string();
    }

    /// The `PORT` environment variable that the poll loop reads to reach this endpoint.
    fn env(&self) -> HashMap<String, String> {
        self.server.env()
    }
}

/// Reads the captured output until every one of `lines` was printed to stdout, in any order.
/// Fails when the output ends first.
async fn wait_for_poll_lines(
    rx: &mut UnboundedReceiver<Option<LogEvent>>,
    lines: &[&str],
) -> anyhow::Result<()> {
    let mut seen = vec![false; lines.len()];
    while !seen.iter().all(|seen| *seen) {
        match rx.recv().await {
            Some(Some(event)) => {
                if let Some(index) = lines
                    .iter()
                    .position(|line| stdout_event_matching(&event, line))
                {
                    seen[index] = true;
                }
            }
            _ => bail!("the poll-loop output ended before the stdout lines {lines:?}"),
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_works_as_expected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = poll.env();
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    poll.set("first");

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);
    Ok(())
}

struct HttpPollServer {
    cancel: CancellationToken,
    thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl HttpPollServer {
    fn stop(mut self) -> anyhow::Result<()> {
        self.cancel.cancel();
        self.join()
    }

    fn join(&mut self) -> anyhow::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| anyhow!("HTTP poll server thread panicked"))?
    }
}

impl Drop for HttpPollServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = self.join();
    }
}

/// A started [`HttpPollServer`], the port it listens on, and the arrival time of each request.
struct HttpPollFixture {
    port: u16,
    server: HttpPollServer,
    arrivals: UnboundedReceiver<Instant>,
}

async fn start_http_poll_server(
    response: Arc<Mutex<String>>,
    forced_port: Option<u16>,
    stall_on_arrival: Option<usize>,
) -> anyhow::Result<HttpPollFixture> {
    let (arrived_tx, arrived_rx) = tokio::sync::mpsc::unbounded_channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let cancel = CancellationToken::new();
    let thread_cancel = cancel.clone();
    let arrival_count = Arc::new(AtomicUsize::new(0));
    let thread = std::thread::Builder::new()
        .name("http-poll-server".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| anyhow!("Failed to build HTTP poll server runtime: {error}"))?;
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::bind((
                    std::net::Ipv4Addr::UNSPECIFIED,
                    forced_port.unwrap_or(0),
                ))
                .await
                {
                    Ok(listener) => listener,
                    Err(error) => {
                        let message = format!("Failed to bind HTTP poll server: {error}");
                        let _ = started_tx.send(Err(message.clone()));
                        return Err(anyhow!(message));
                    }
                };
                let host_http_port = listener
                    .local_addr()
                    .map_err(|error| anyhow!("Failed to read HTTP poll server address: {error}"))?
                    .port();
                let _ = started_tx.send(Ok(host_http_port));
                let route = Router::new().route(
                    "/poll",
                    get(move || {
                        let arrived_tx = arrived_tx.clone();
                        let response = response.clone();
                        let arrival_count = arrival_count.clone();
                        async move {
                            let arrival = arrival_count.fetch_add(1, Ordering::Relaxed) + 1;
                            let body = response.lock().unwrap().clone();
                            let _ = arrived_tx.send(Instant::now());
                            if stall_on_arrival == Some(arrival) {
                                std::future::pending::<()>().await;
                            }
                            body
                        }
                    }),
                );

                tokio::select! {
                    _ = thread_cancel.cancelled() => Ok(()),
                    result = axum::serve(listener, route) => {
                        result.map_err(|error| anyhow!("HTTP poll server failed: {error}"))
                    }
                }
            })
        })
        .map_err(|error| anyhow!("Failed to spawn HTTP poll server thread: {error}"))?;
    let server = HttpPollServer {
        cancel,
        thread: Some(thread),
    };
    let port = started_rx
        .await
        .map_err(|_| anyhow!("HTTP poll server stopped before reporting its port"))?
        .map_err(|error| anyhow!(error))?;

    Ok(HttpPollFixture {
        port,
        server,
        arrivals: arrived_rx,
    })
}

/// Waits until `count` requests arrive at the poll server. On a timeout the error says how many
/// arrived, how long the wait took, and the time between the first and the last arrival.
async fn wait_for_http_polls(
    arrived: &mut UnboundedReceiver<Instant>,
    count: usize,
    timeout: Duration,
    what: &str,
) -> anyhow::Result<()> {
    let wait_started = Instant::now();
    let mut arrivals = Vec::with_capacity(count);
    within(timeout, format!("{count} polls {what}"), async {
        while arrivals.len() < count {
            arrivals.push(
                arrived
                    .recv()
                    .await
                    .ok_or_else(|| anyhow!("HTTP poll server stopped before the next request"))?,
            );
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|error| {
        let handler_span = arrivals
            .first()
            .zip(arrivals.last())
            .map(|(first, last)| last.duration_since(*first));
        anyhow!(
            "{error}: only {}/{count} polls arrived (elapsed {:?}, handler span {:?})",
            arrivals.len(),
            wait_started.elapsed(),
            handler_span
        )
    })?
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_http_failures_are_retried(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides::configured(|config| {
        config.retry = RetryConfig {
            max_attempts: 30,
            min_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
            multiplier: 1.5,
            max_jitter_factor: None,
        };
    });
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));

    let HttpPollFixture {
        port: host_http_port,
        server: http_server,
        arrivals: mut poll_arrivals,
    } = start_http_poll_server(response.clone(), None, Some(3)).await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("POLL_DELAY_NANOS".to_string(), "10000000".to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "start_polling",
            data_value!("stop now"),
        )
        .await?;

    within(
        FIRST_POLL_TIMEOUT,
        "the poll loop to start",
        wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT]),
    )
    .await??;

    wait_for_http_polls(
        &mut poll_arrivals,
        3,
        INITIAL_POLLS_TIMEOUT,
        "after guest readiness",
    )
    .await?;

    // Kill the HTTP server
    http_server.stop()?;

    // Wait more than the poll cycle time
    tokio::time::sleep(SERVER_DOWN_TIME).await;

    // Restart the HTTP server (TODO: another test could have taken the port for now - we need to retry until we can bind again)
    let HttpPollFixture {
        port: _,
        server: http_server,
        arrivals: mut poll_arrivals,
    } = start_http_poll_server(response.clone(), Some(host_http_port), None).await?;

    // Wait until more polls are coming in
    wait_for_http_polls(
        &mut poll_arrivals,
        3,
        SETTLE_TIMEOUT,
        "after the server restart",
    )
    .await?;

    // Finish signal

    {
        let mut response = response.lock().unwrap();
        *response = "stop now".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .position(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .ok_or_else(|| anyhow!("polling invocation start is missing from the oplog"))?;
    let invocation_end = oplog
        .iter()
        .rposition(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .ok_or_else(|| anyhow!("polling invocation end is missing from the oplog"))?;
    assert!(
        oplog[invocation_start..=invocation_end]
            .iter()
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error)
                    if error.kind == OplogErrorKind::Invocation
                        && error.error.contains("in-function retry")
            )),
        "polling invocation did not persist evidence of retrying an HTTP failure"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.stop()?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_works_as_expected_async_http(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient3");
    let mut env = poll.env();
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    poll.set("first");

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(300_000)]
async fn long_running_poll_loop_interrupting_and_resuming_by_second_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), poll.env(), Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, CALL_TIMEOUT)
        .await?;

    // Running can describe initialization before the poll invocation starts.
    within(
        SETTLE_TIMEOUT,
        "the poll loop to start",
        wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]),
    )
    .await??;

    let values1 = executor
        .get_running_workers_metadata(
            &worker_id.environment_id,
            &agent_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
        )
        .await?;

    executor.interrupt(&worker_id).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, QUICK_STATUS_TIMEOUT)
        .await?;

    let values2 = executor
        .get_running_workers_metadata(
            &worker_id.environment_id,
            &agent_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
        )
        .await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "start_polling",
            data_value!("second"),
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, CALL_TIMEOUT)
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    poll.set("first");

    // wait for the first invocation to finish
    wait_for_poll_lines(&mut rx, &[POLL_LOOP_FINISHED]).await?;

    poll.set("second");

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);

    assert!(!values1.is_empty());
    // first running
    assert!(values2.is_empty());
    // first interrupted
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_connection_breaks_on_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), poll.env(), Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]).await?;

    executor.interrupt(&worker_id).await?;

    drain_connection(rx).await;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_connection_retry_does_not_resume_interrupted_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), poll.env(), Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, SETTLE_TIMEOUT)
        .await?;

    // Wait for the poll loop to actually start before interrupting
    within(
        SETTLE_TIMEOUT,
        "the poll loop to start",
        wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]),
    )
    .await??;

    executor.interrupt(&worker_id).await?;

    // Drain the log stream with a timeout to verify it terminates naturally after interrupt
    within(
        SETTLE_TIMEOUT,
        "the log stream to end after the interrupt",
        drain_connection(rx),
    )
    .await?;

    let status1 = executor.get_worker_metadata(&worker_id).await?;

    {
        let result = executor.capture_output_with_termination(&worker_id).await;
        assert!(
            result.is_err(),
            "an interrupted agent must not accept a new output connection"
        );
    };

    sleep(NO_RESUME_WINDOW).await;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);

    assert_eq!(status1.status, AgentStatus::Interrupted);
    assert_eq!(status2.status, AgentStatus::Interrupted);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_connection_can_be_restored_after_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), poll.env(), Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    // AgentStatus::Running is set when the invocation is recorded, before the guest
    // reaches the poll loop. Wait for the first loop iteration so interrupting this
    // worker reliably exercises the interrupted-connection path instead of racing a
    // not-yet-started invocation.
    within(
        SETTLE_TIMEOUT,
        "the poll loop to start",
        wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]),
    )
    .await??;

    executor.interrupt(&worker_id).await?;

    within(
        SETTLE_TIMEOUT,
        "the log stream to end after the interrupt",
        drain_connection(rx),
    )
    .await?;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    // wait for one loop to finish
    wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]).await?;

    // check we are getting the full last loop
    wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT]).await?;
    // change the response. Next loop will be the last
    poll.set("first");
    wait_for_poll_lines(&mut rx, &[RECEIVED_FIRST, POLL_LOOP_FINISHED]).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, QUICK_STATUS_TIMEOUT)
        .await?;

    let status4 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(poll);

    assert_eq!(status2.status, AgentStatus::Interrupted);
    assert_eq!(status4.status, AgentStatus::Idle);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_worker_can_be_deleted_after_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let poll = PollEndpoint::serve("initial").await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), poll.env(), Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    // Running can describe initialization before the poll invocation starts.
    within(
        SETTLE_TIMEOUT,
        "the poll loop to start",
        wait_for_poll_lines(&mut rx, &[CALLING_THE_POLL_ENDPOINT, RECEIVED_INITIAL]),
    )
    .await??;

    within(
        SETTLE_TIMEOUT,
        "the interrupt of the poll-loop worker",
        executor.interrupt(&worker_id),
    )
    .await??;

    within(
        SETTLE_TIMEOUT,
        "the log stream to end after the interrupt",
        drain_connection(rx),
    )
    .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.delete_worker(&worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await;

    drop(executor);
    drop(poll);

    assert!(metadata.is_err(), "a deleted agent must have no metadata");
    Ok(())
}
