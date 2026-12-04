use crate::http_test_context::{BodySender, HttpTestContext, streaming_body};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentId, OwnedAgentId};
use golem_test_framework::components::worker_service::WorkerService;
use golem_test_framework::components::worker_service::restartable::RestartableWorkerService;
use golem_test_framework::config::{
    EnvBasedTestDependencies, WorkerExecutorClusterControl, WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::TestDsl;
use reqwest::{Method, Response, StatusCode};
use std::future::Future;
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(WorkerExecutorClusterControlStub);

/// The bound for opening a streaming echo and for receiving its first echoed chunk.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an open response may take to abort after the executors are killed.
const EXECUTOR_LOSS_ABORT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an open response may take to abort after its serving process is killed.
const SERVING_LOSS_ABORT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a service with a short request body idle timeout may take to send a response head.
const SHORT_BODY_RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the service may take to count the explicit cancellations of ended sessions.
const CANCELLATION_COUNT_TIMEOUT: Duration = Duration::from_secs(20);

struct RawHttpProcessLossContext {
    http: HttpTestContext,
}

#[test_dep(scope = PerWorker)]
async fn raw_http_process_loss_context(
    deps: &EnvBasedTestDependencies,
) -> RawHttpProcessLossContext {
    let http =
        HttpTestContext::builder("golem_it_agent_rpc_rust_release", "golem-it:agent-rpc-rust")
            .agents(["RawHttpRouter"])
            .build(deps)
            .await
            .unwrap();

    RawHttpProcessLossContext { http }
}

/// An echo request whose first chunk has come back. The request body stays open while `body`
/// is alive.
struct StreamingEcho {
    body: BodySender,
    response: Response,
}

async fn open_streaming_echo(
    context: &RawHttpProcessLossContext,
    base_url: reqwest::Url,
) -> anyhow::Result<StreamingEcho> {
    let (tx, body) = streaming_body(2);
    tx.send(Ok(b"first-chunk".to_vec())).await?;
    let mut response = tokio::time::timeout(
        STREAM_TIMEOUT,
        context
            .http
            .client
            .request(Method::POST, base_url.join("/raw/echo")?)
            .body(body)
            .send(),
    )
    .await??;
    anyhow::ensure!(response.status() == StatusCode::OK);
    let echoed = tokio::time::timeout(STREAM_TIMEOUT, response.chunk()).await??;
    anyhow::ensure!(echoed.as_deref() == Some(b"first-chunk".as_slice()));
    Ok(StreamingEcho { body: tx, response })
}

async fn agent_count(context: &RawHttpProcessLossContext) -> anyhow::Result<usize> {
    let agents = context
        .http
        .ephemeral_agents("RawHttpRouter", 100, true)
        .await?;
    Ok(agents.len())
}

/// Kills every worker executor, runs `body`, and restarts the executors whatever `body`
/// returned.
async fn with_executors_down<T>(
    cluster: &WorkerExecutorClusterControlStub,
    body: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    cluster
        .kill_all_and_wait(60_000)
        .await
        .map_err(anyhow::Error::msg)?;
    let result = body.await;
    cluster.restart_all().await;
    result
}

/// A separate worker service whose request body idle timeout is 2 seconds.
async fn short_body_timeout_service(
    context: &RawHttpProcessLossContext,
) -> anyhow::Result<RestartableWorkerService> {
    RestartableWorkerService::start_with_env_vars(
        &context.http.user.deps,
        vec![(
            "GOLEM_ADVANCED__WORKER_SERVICE__HTTP_SESSION__REQUEST_BODY_IDLE_TIMEOUT".into(),
            "2s".into(),
        )],
    )
    .await
}

#[test]
#[timeout("2m")]
async fn lifecycle_executor_loss_after_head(
    context: &RawHttpProcessLossContext,
    cluster: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    let StreamingEcho {
        body: _request_body,
        mut response,
    } = open_streaming_echo(context, context.http.base_url.clone()).await?;
    let before = agent_count(context).await?;
    anyhow::ensure!(before > 0, "active ephemeral was absent from enumeration");

    let (terminal, before) = with_executors_down(cluster, async {
        let terminal = tokio::time::timeout(EXECUTOR_LOSS_ABORT_TIMEOUT, response.chunk()).await;
        Ok::<_, anyhow::Error>((terminal, before))
    })
    .await?;

    let terminal =
        terminal.map_err(|_| anyhow::anyhow!("response did not abort after executor loss"))?;
    anyhow::ensure!(
        terminal.is_err(),
        "executor loss returned successful EOF: {terminal:?}"
    );
    anyhow::ensure!(
        agent_count(context).await? == before,
        "request was dispatched to a replacement agent"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn request_body_idle_timeout_is_catchable_without_interrupting_the_owner(
    context: &RawHttpProcessLossContext,
) -> anyhow::Result<()> {
    let service = short_body_timeout_service(context).await?;
    let url = reqwest::Url::parse(&format!(
        "http://127.0.0.1:{}/raw/catch-input",
        service.custom_request_port()
    ))?;
    let (tx, body) = streaming_body(2);
    tx.send(Ok(b"before-timeout".to_vec())).await?;
    let response = tokio::time::timeout(
        SHORT_BODY_RESPONSE_TIMEOUT,
        context.http.client.post(url).body(body).send(),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let owner = OwnedAgentId::new(
        context.http.env_id,
        &AgentId(uuid::Uuid::parse_str(
            response.headers()["x-echo-agent"].to_str()?,
        )?),
    );
    assert_eq!(
        response.bytes().await?,
        b"before-timeout|HTTP request body idle timeout|handled".as_slice()
    );
    drop(tx);
    let oplog = context
        .http
        .user
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "request-body failure must not interrupt its owner"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn steady_request_body_preserves_bytes_over_many_idle_intervals(
    context: &RawHttpProcessLossContext,
) -> anyhow::Result<()> {
    let service = short_body_timeout_service(context).await?;
    let url = reqwest::Url::parse(&format!(
        "http://127.0.0.1:{}/raw/echo",
        service.custom_request_port()
    ))?;
    let (tx, body) = streaming_body(1);
    tx.send(Ok(b"first".to_vec())).await?;
    let mut response = tokio::time::timeout(
        SHORT_BODY_RESPONSE_TIMEOUT,
        context.http.client.post(url).body(body).send(),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.chunk().await?.unwrap(), b"first".as_slice());
    let mut expected = Vec::new();
    for i in 0..24 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let chunk = format!("-{i:02}-payload").into_bytes();
        expected.extend_from_slice(&chunk);
        tx.send(Ok(chunk)).await?;
    }
    drop(tx);
    assert_eq!(response.bytes().await?, expected);
    Ok(())
}

async fn explicit_cancellations(metrics_port: u16) -> anyhow::Result<u64> {
    let metrics = reqwest::get(format!("http://127.0.0.1:{metrics_port}/metrics"))
        .await?
        .text()
        .await?;
    Ok(metrics
        .lines()
        .find_map(|line| line.strip_prefix("golem_http_session_explicit_cancellations_total "))
        .map(|value| value.trim().parse::<f64>())
        .transpose()?
        .unwrap_or_default() as u64)
}

#[test]
#[timeout("2m")]
async fn unread_incomplete_body_does_not_wait_for_acceptance_through_an_outage(
    context: &RawHttpProcessLossContext,
    cluster: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    let service = short_body_timeout_service(context).await?;
    with_executors_down(cluster, async {
        let request = format!(
            "POST /raw/echo HTTP/1.1\r\nHost: {}\r\nContent-Length: 100\r\n\r\nx",
            context.http.host_header.to_str()?
        );
        let mut connected =
            TcpStream::connect(("127.0.0.1", service.custom_request_port())).await?;
        connected.write_all(request.as_bytes()).await?;
        let mut disconnected =
            TcpStream::connect(("127.0.0.1", service.custom_request_port())).await?;
        disconnected.write_all(request.as_bytes()).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(disconnected);

        let mut head = Vec::new();
        tokio::time::timeout(SHORT_BODY_RESPONSE_TIMEOUT, async {
            let mut buffer = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = connected.read(&mut buffer).await?;
                anyhow::ensure!(read > 0, "connection closed before a response head");
                head.extend_from_slice(&buffer[..read]);
            }
            Ok(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("an unread body waited for acceptance without a bound"))??;
        anyhow::ensure!(
            head.starts_with(b"HTTP/1.1 504"),
            "unexpected response: {}",
            String::from_utf8_lossy(&head)
        );

        // The disconnected client sees no response, so the ended sessions are counted instead.
        tokio::time::timeout(CANCELLATION_COUNT_TIMEOUT, async {
            while explicit_cancellations(service.http_port()).await? < 2 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("a disconnected request kept its session"))??;
        Ok::<_, anyhow::Error>(())
    })
    .await
}

#[test]
#[timeout("3m")]
async fn lifecycle_serving_process_loss(context: &RawHttpProcessLossContext) -> anyhow::Result<()> {
    let deps = &context.http.user.deps;
    let service = RestartableWorkerService::start(deps).await?;
    let base_url = reqwest::Url::parse(&format!(
        "http://127.0.0.1:{}",
        service.custom_request_port()
    ))?;
    let StreamingEcho {
        body: _request_body,
        mut response,
    } = open_streaming_echo(context, base_url).await?;
    let before = agent_count(context).await?;
    anyhow::ensure!(before > 0, "active ephemeral was absent from enumeration");

    service.kill().await;
    let terminal = tokio::time::timeout(SERVING_LOSS_ABORT_TIMEOUT, response.chunk()).await;
    service.restart().await;

    let terminal = terminal
        .map_err(|_| anyhow::anyhow!("response did not abort after serving process loss"))?;
    anyhow::ensure!(
        terminal.is_err(),
        "serving process loss returned successful EOF: {terminal:?}"
    );
    anyhow::ensure!(
        agent_count(context).await? == before,
        "request was dispatched to a replacement agent"
    );
    Ok(())
}
