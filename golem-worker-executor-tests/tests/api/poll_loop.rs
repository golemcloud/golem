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
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);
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

async fn start_http_poll_server(
    response: Arc<Mutex<String>>,
    forced_port: Option<u16>,
    stall_on_arrival: Option<usize>,
) -> anyhow::Result<(
    u16,
    HttpPollServer,
    tokio::sync::mpsc::UnboundedReceiver<Instant>,
)> {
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
    let host_http_port = started_rx
        .await
        .map_err(|_| anyhow!("HTTP poll server stopped before reporting its port"))?
        .map_err(|error| anyhow!(error))?;

    Ok((host_http_port, server, arrived_rx))
}

async fn wait_for_http_polls(
    arrived: &mut tokio::sync::mpsc::UnboundedReceiver<Instant>,
    arrivals: &mut Vec<Instant>,
    count: usize,
) -> anyhow::Result<()> {
    while arrivals.len() < count {
        arrivals.push(
            arrived
                .recv()
                .await
                .ok_or_else(|| anyhow!("HTTP poll server stopped before the next request"))?,
        );
    }
    Ok(())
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
    let executor = start_customized(
        deps,
        &context,
        None,
        Some(RetryConfig {
            max_attempts: 30,
            min_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
            multiplier: 1.5,
            max_jitter_factor: None,
        }),
        None,
        None,
        None,
    )
    .await?;

    let response = Arc::new(Mutex::new("initial".to_string()));

    let (host_http_port, http_server, mut poll_arrivals) =
        start_http_poll_server(response.clone(), None, Some(3)).await?;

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

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(Some(event))
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") =>
                {
                    return Ok(());
                }
                Some(Some(_)) => {}
                _ => return Err(anyhow!("Poll-loop output ended before the first request")),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    let initial_wait_started = Instant::now();
    let mut initial_arrivals = Vec::with_capacity(3);
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for_http_polls(&mut poll_arrivals, &mut initial_arrivals, 3),
    )
    .await
    .map_err(|_| {
        let handler_span = initial_arrivals
            .first()
            .zip(initial_arrivals.last())
            .map(|(first, last)| last.duration_since(*first));
        anyhow!(
            "Only {}/3 polls arrived in 2 seconds after guest readiness (elapsed {:?}, handler span {:?})",
            initial_arrivals.len(),
            initial_wait_started.elapsed(),
            handler_span
        )
    })??;

    // Kill the HTTP server
    http_server.stop()?;

    // Wait more than the poll cycle time
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Restart the HTTP server (TODO: another test could have taken the port for now - we need to retry until we can bind again)
    let (_, http_server, mut poll_arrivals) =
        start_http_poll_server(response.clone(), Some(host_http_port), None).await?;

    // Wait until more polls are coming in
    let restart_wait_started = Instant::now();
    let mut restarted_arrivals = Vec::with_capacity(3);
    tokio::time::timeout(
        Duration::from_secs(30),
        wait_for_http_polls(&mut poll_arrivals, &mut restarted_arrivals, 3),
    )
    .await
    .map_err(|_| {
        let handler_span = restarted_arrivals
            .first()
            .zip(restarted_arrivals.last())
            .map(|(first, last)| last.duration_since(*first));
        anyhow!(
            "Only {}/3 polls arrived in 30 seconds after server restart (elapsed {:?}, handler span {:?})",
            restarted_arrivals.len(),
            restart_wait_started.elapsed(),
            handler_span
        )
    })??;

    // Finish signal

    {
        let mut response = response.lock().unwrap();
        *response = "stop now".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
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
    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient3");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);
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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;

    // Running can describe initialization before the poll invocation starts.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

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
        .wait_for_status(&worker_id, AgentStatus::Interrupted, Duration::from_secs(5))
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
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    // wait for the first invocation to finish
    {
        let mut found = false;
        while !found {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Poll loop finished\n") {
                        found = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    {
        let mut response = response.lock().unwrap();
        *response = "second".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);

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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut found1 = false;
        let mut found2 = false;
        while !(found1 && found2) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        found2 = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    executor.interrupt(&worker_id).await?;

    drain_connection(rx).await;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);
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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(30))
        .await?;

    // Wait for the poll loop to actually start before interrupting
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    executor.interrupt(&worker_id).await?;

    // Drain the log stream with a timeout to verify it terminates naturally after interrupt
    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;

    let status1 = executor.get_worker_metadata(&worker_id).await?;

    {
        let result = executor.capture_output_with_termination(&worker_id).await;
        assert!(result.is_err());
    };

    sleep(Duration::from_secs(2)).await;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);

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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    // AgentStatus::Running is set when the invocation is recorded, before the guest
    // reaches the poll loop. Wait for the first loop iteration so interrupting this
    // worker reliably exercises the interrupted-connection path instead of racing a
    // not-yet-started invocation.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    executor.interrupt(&worker_id).await?;

    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    // wait for one loop to finish
    {
        let mut found1 = false;
        let mut found2 = false;
        while !(found1 && found2) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        found2 = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    // check we are getting the full last loop
    {
        let mut found1 = false;
        let mut found2 = false;
        let mut found3 = false;
        while !(found1 && found2 && found3) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received first\n") {
                        found2 = true;
                    } else if stdout_event_matching(&event, "Poll loop finished\n") {
                        found3 = true;
                    }

                    if found1 && !found2 {
                        // change the response. Next loop will be the last
                        {
                            let mut response = response.lock().unwrap();
                            *response = "first".to_string();
                        }
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(5))
        .await?;

    let status4 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    drop(http_server);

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

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let route = Router::new().route(
        "/poll",
        get(move || async move {
            let body = response_clone.lock().unwrap();
            body.clone()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    // Running can describe initialization before the poll invocation starts.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    tokio::time::timeout(Duration::from_secs(30), executor.interrupt(&worker_id))
        .await
        .map_err(|_| anyhow!("Timed out interrupting poll-loop worker"))??;

    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.delete_worker(&worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await;

    drop(executor);
    drop(http_server);

    assert!(metadata.is_err());
    Ok(())
}
