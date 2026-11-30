use super::{assert_invocation_receipt, assert_no_invocation_receipt};
use crate::custom_api::http_test_context::{
    HttpTestContext, per_database_test_context, streaming_body,
};
use anyhow::Context;
use golem_client::api::WorkerClient;
use golem_common::base_model::agent::AgentTypeName;
use golem_common::base_model::http_api_deployment::HttpApiDeploymentAgentOptions;
use golem_common::model::agent::{AgentMetadataDto, OwnedAgentId};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentSecurity, TestSessionHeaderAgentSecurity,
};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogPageEntry,
};
use golem_common::model::{AgentStatus, ScanCursor};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::model::IFSEntry;
use reqwest::{Method, StatusCode};
use std::error::Error as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

/// How long a new private execution may take to appear in the agent listing.
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(10);
/// How long a private execution may take to stop after its client goes away.
const STOP_DEADLINE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a raw HTTP/1.1 exchange may take until the server closes the connection.
const RAW_READ_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// The bound for each step of the 256 KiB duplex exchange.
const LARGE_STREAM_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a still-running producer must not be reported as stopped.
const STILL_RUNNING_WINDOW: Duration = Duration::from_millis(100);

async fn build_raw_router_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder("golem_it_agent_rpc_rust_release", "golem-it:agent-rpc-rust")
        .agents(["RawHttpRouter"])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_raw_router_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

#[test]
#[timeout("60s")]
async fn anonymous_router_files_and_responses_apply_public_cache_policy(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    router_files_and_responses_apply_cache_policy(raw_router_context, false).await
}

#[test]
#[timeout("60s")]
async fn authenticated_router_files_and_responses_apply_private_cache_policy(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    router_files_and_responses_apply_cache_policy(raw_router_context, true).await
}

/// Deploys a router with a mounted file, without security or with test-session security when
/// `authenticated`, and checks the cache headers of its file and raw responses.
async fn router_files_and_responses_apply_cache_policy(
    raw_router_context: &HttpTestContext,
    authenticated: bool,
) -> anyhow::Result<()> {
    let agent_type = if authenticated {
        "AuthenticatedHttpRouter"
    } else {
        "StaticHttpRouter"
    };
    let context =
        HttpTestContext::builder("golem_it_agent_rpc_rust_release", "golem-it:agent-rpc-rust")
            .agent_with(
                agent_type,
                HttpApiDeploymentAgentOptions {
                    security: authenticated.then(|| {
                        HttpApiDeploymentAgentSecurity::TestSessionHeader(
                            TestSessionHeaderAgentSecurity {
                                header_name: "x-session".into(),
                            },
                        )
                    }),
                },
            )
            .files(
                agent_type,
                vec![IFSEntry {
                    source_path: "initial-file-system/files/foo.txt".into(),
                    target_path: CanonicalFilePath::from_abs_str("/assets/asset.txt").unwrap(),
                    permissions: AgentFilePermissions::ReadOnly,
                }],
            )
            .build(&raw_router_context.user.deps)
            .await?;
    for (path, anonymous_policy, body) in [
        ("/raw/static/asset.txt", Some("no-cache"), "foo\n"),
        ("/raw/static/missing.txt", None, ""),
        (
            "/raw/cache-public",
            Some("public, max-age=60"),
            "cache-body",
        ),
        ("/raw/cache-no-store", Some("no-store"), "cache-body"),
    ] {
        let response = context.get(path).header("x-session", "{}").send().await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        if path == "/raw/static/asset.txt" {
            assert_no_invocation_receipt(&response);
        } else {
            assert_invocation_receipt(&context, &response).await?;
        }
        let expected = if authenticated {
            Some(if anonymous_policy == Some("no-store") {
                "private, no-store"
            } else {
                "private, no-cache"
            })
        } else {
            anonymous_policy
        };
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .map(|v| v.to_str().unwrap()),
            expected,
            "{path}"
        );
        if !authenticated {
            let vary = response.headers()["vary"].to_str()?;
            for name in ["Authorization", "Cookie", "Golem-Token"] {
                assert!(
                    vary.split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case(name))
                );
            }
        }
        if path.contains("cache-") {
            let vary = response.headers()["vary"].to_str()?;
            assert!(
                vary.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("Accept-Language"))
            );
        }
        assert_eq!(response.text().await?, body, "{path}");
    }
    if authenticated {
        let denied = context.get("/raw/static/asset.txt").send().await?;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(denied.headers()["cache-control"], "no-cache");
    }
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_invocation_receipts_preserve_keys_without_deduplication(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let counter_url = format!("http://{}/", listener.local_addr()?);
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move || {
            let observed = observed.clone();
            async move { (observed.fetch_add(1, Ordering::SeqCst) + 1).to_string() }
        }),
    );
    let mut servers = tokio::task::JoinSet::new();
    servers.spawn(async move { axum::serve(listener, app).await });
    let mut ids = Vec::new();
    for expected in ["1", "2"] {
        let response = raw_router_context
            .post("/raw/count-effect")
            .header("Idempotency-Key", "Same/Case-Sensitive:Key")
            .header("x-counter-url", &counter_url)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-echo-idempotency-key"],
            "Same/Case-Sensitive:Key"
        );
        ids.push(assert_invocation_receipt(raw_router_context, &response).await?);
        assert_eq!(response.text().await?, expected);
    }
    assert_ne!(ids[0].id(), ids[1].id());
    assert_eq!(count.load(Ordering::SeqCst), 2);
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_streams_duplex_and_preserves_request(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let (tx, body) = streaming_body(2);
    tx.send(Ok(b"first-asymmetric".to_vec())).await?;
    let request = raw_router_context
        .request(Method::PATCH, "/raw/echo-path?q=a%2Fb")
        .body(body);
    let response_task = tokio::spawn(async move { request.send().await });
    let mut response = tokio::time::timeout(STREAM_TIMEOUT, response_task).await???;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-echo-method"], "PATCH");
    assert_eq!(response.headers()["x-echo-path"], "/raw/echo-path");
    assert_eq!(response.headers()["x-echo-query"], "q=a%2Fb");
    let cookies: Vec<_> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();
    assert_eq!(
        cookies,
        vec![b"first=one".to_vec(), b"second=\x80".to_vec()]
    );
    let first = tokio::time::timeout(STREAM_TIMEOUT, response.chunk())
        .await??
        .unwrap();
    assert_eq!(first, b"first-asymmetric".as_slice());
    tx.send(Ok(b"-second".to_vec())).await?;
    drop(tx);
    assert_eq!(response.bytes().await?, b"-second".as_slice());
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_handles_large_incremental_duplex(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let first = vec![b'a'; 256 * 1024];
    let second = vec![b'b'; 256 * 1024];
    let (tx, body) = streaming_body(1);
    tx.send(Ok(first.clone())).await?;
    let request = raw_router_context.post("/raw/large").body(body);
    let mut response = tokio::time::timeout(LARGE_STREAM_TIMEOUT, request.send()).await??;
    let received_first = tokio::time::timeout(LARGE_STREAM_TIMEOUT, async {
        let mut received = Vec::with_capacity(first.len());
        while received.len() < first.len() {
            let chunk = response
                .chunk()
                .await?
                .ok_or_else(|| anyhow::anyhow!("response ended before the first payload"))?;
            received.extend_from_slice(&chunk);
        }
        anyhow::ensure!(
            received.len() == first.len(),
            "response crossed the request payload boundary"
        );
        anyhow::Ok(received)
    })
    .await??;
    assert_eq!(received_first, first);
    tx.send(Ok(second.clone())).await?;
    drop(tx);
    assert_eq!(
        tokio::time::timeout(LARGE_STREAM_TIMEOUT, response.bytes()).await??,
        second
    );
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_returns_before_request_body_finishes(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let (tx, body) = streaming_body(1);
    tx.send(Ok(b"still-open".to_vec())).await?;
    let response = tokio::time::timeout(
        STREAM_TIMEOUT,
        raw_router_context
            .post("/raw/early-response")
            .body(body)
            .send(),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(response.bytes().await?, b"accepted".as_slice());
    drop(tx);
    Ok(())
}

#[test]
async fn raw_router_http_body_rules(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    for (method, path, status, expected, expected_content_length) in [
        (Method::GET, "/raw/empty", 200, b"".as_slice(), None),
        (
            Method::GET,
            "/raw/400",
            400,
            b"guest-error".as_slice(),
            None,
        ),
        (
            Method::GET,
            "/raw/known-one",
            200,
            b"K".as_slice(),
            Some("1"),
        ),
        (Method::HEAD, "/raw/head", 200, b"".as_slice(), None),
        (Method::GET, "/raw/204", 204, b"".as_slice(), None),
        (Method::GET, "/raw/205", 205, b"".as_slice(), Some("0")),
        (Method::GET, "/raw/304", 304, b"".as_slice(), Some("17")),
        (Method::GET, "/raw/cl-zero", 200, b"".as_slice(), Some("0")),
    ] {
        let response = raw_router_context.request(method, path).send().await?;
        assert_eq!(response.status().as_u16(), status, "{path}");
        assert_invocation_receipt(raw_router_context, &response).await?;
        assert_eq!(
            response
                .headers()
                .get("content-length")
                .map(|value| value.to_str())
                .transpose()?,
            expected_content_length,
            "{path}"
        );
        assert_eq!(response.bytes().await?.as_ref(), expected, "{path}");
    }
    Ok(())
}

#[test]
async fn raw_router_rejects_invalid_response_head(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    for path in ["/raw/invalid-status", "/raw/invalid-header"] {
        let response = raw_router_context.get(path).send().await?;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
        assert_invocation_receipt(raw_router_context, &response).await?;
    }
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_reports_content_length_mismatches(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    for path in ["/raw/short-cl", "/raw/overlong-cl"] {
        let response = raw_router_context.get(path).send().await;
        match response {
            Ok(response) => {
                assert_eq!(response.status(), StatusCode::OK, "{path}");
                assert!(
                    response.bytes().await.is_err(),
                    "{path} body unexpectedly succeeded"
                );
            }
            Err(error) => {
                // An immediate body error can abort before Hyper flushes the head.
                let mut source = error.source();
                let mut incomplete_message = false;
                while let Some(cause) = source {
                    if let Some(cause) = cause.downcast_ref::<hyper::Error>() {
                        incomplete_message |= cause.is_incomplete_message();
                    }
                    source = cause.source();
                }
                assert!(
                    error.is_request()
                        && !error.is_connect()
                        && !error.is_timeout()
                        && incomplete_message,
                    "{path}: unexpected send failure: {error:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_reports_a_late_body_failure(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let (release_failure, wait_for_response) = tokio::sync::oneshot::channel::<()>();
    let body = reqwest::Body::wrap_stream(futures::stream::once(async move {
        wait_for_response.await.unwrap();
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"fail-now"))
    }));
    let mut response = raw_router_context
        .post("/raw/result-late-fail")
        .body(body)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("transfer-encoding")
            .map(|v| v.as_bytes()),
        Some(b"chunked".as_slice()),
        "{:?} {:?}",
        response.version(),
        response.headers()
    );
    assert_eq!(response.chunk().await?.unwrap(), b"before-error".as_slice());
    release_failure.send(()).unwrap();
    let terminal = response.chunk().await;
    assert!(terminal.is_err(), "late failure returned {terminal:?}");
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_never_completes_a_withheld_final_byte(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = raw_router_context
        .post("/raw/one-byte-late-fail")
        .body("fail-now")
        .send()
        .await;
    // The final byte is withheld, so Hyper may abort before flushing the head.
    // In neither case may the client receive the promised byte and successful EOF.
    if let Ok(response) = response {
        if response.status() == StatusCode::OK {
            assert!(response.bytes().await.is_err());
        } else {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        }
    }
    Ok(())
}

#[test]
#[timeout("30s")]
async fn raw_router_cl_zero_late_failure_is_rejected_before_head(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = raw_router_context
        .post("/raw/cl-zero-late-fail")
        .body("release-failure")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    Ok(())
}

/// Sends `request` on a new connection to `127.0.0.1:port` and reads the response until the
/// server closes the connection.
async fn raw_exchange(port: u16, request: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await?;
    socket.write_all(request).await?;
    let mut wire = Vec::new();
    tokio::time::timeout(RAW_READ_TIMEOUT, socket.read_to_end(&mut wire)).await??;
    Ok(wire)
}

#[test]
#[timeout("30s")]
async fn raw_router_uses_official_transport_framing(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let deps = &raw_router_context.user.deps;
    let host = raw_router_context.host_header.to_str()?;
    let gateway_port = raw_router_context.base_url.port().unwrap();
    for (port, fields, body, status) in [
        (
            gateway_port,
            "Content-Length: 0\r\nContent-Length: 0\r\nConnection: close\r\n",
            "",
            200,
        ),
        (gateway_port, "Content-Length: 0, 0\r\n", "", 400),
        (
            gateway_port,
            "Content-Length: 0\r\nContent-Length: 1\r\n",
            "",
            400,
        ),
        (
            gateway_port,
            "Content-Length: 0\r\nTransfer-Encoding: chunked\r\n",
            "0\r\n\r\n",
            200,
        ),
        (
            gateway_port,
            "Transfer-Encoding: chunked\r\nContent-Length: 0\r\n",
            "0\r\n\r\n",
            200,
        ),
        (
            gateway_port,
            "Transfer-Encoding: gzip, chunked\r\nConnection: close\r\n",
            "0\r\n\r\n",
            501,
        ),
        (gateway_port, "Transfer-Encoding: gzip\r\n", "", 400),
    ] {
        // Hyper closes TE+CL and invalid-framing connections without an explicit close header.
        let wire = raw_exchange(
            port,
            format!("POST /raw/empty HTTP/1.1\r\nHost: {host}\r\n{fields}\r\n{body}").as_bytes(),
        )
        .await?;
        assert!(
            wire.starts_with(format!("HTTP/1.1 {status} ").as_bytes()),
            "{fields}: {wire:?}"
        );
    }

    let wire = raw_exchange(
        deps.worker_service().http_port(),
        b"GET /healthcheck HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert!(
        !wire.starts_with(b"HTTP/1.1 400 "),
        "management listener unexpectedly enabled strict framing"
    );
    assert!(wire.starts_with(b"HTTP/1.1 "));
    Ok(())
}

#[test]
#[timeout("30s")]
async fn raw_router_h2c_preserves_304_representation_length(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let host = raw_router_context.host_header.to_str()?;
    let port = raw_router_context.base_url.port().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .http2_prior_knowledge()
        .resolve(host, std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        .build()?;
    let mut url = raw_router_context.base_url.join("/raw/304")?;
    url.set_host(Some(host))?;
    url.set_port(None)
        .map_err(|_| anyhow::anyhow!("invalid test URL"))?;
    let response = client.get(url).send().await?;
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()["content-length"], "17");
    assert!(response.bytes().await?.is_empty());
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_accepts_large_producer_chunk(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = raw_router_context.get("/raw/large-chunk").send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await?.as_ref(), vec![0xab; 512 * 1024]);
    Ok(())
}

#[test]
#[timeout("60s")]
async fn disconnect_before_head_stops_private_execution(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let raw_router_context = &build_raw_router_context(&raw_router_context.user.deps).await;
    disconnect_stops_private_execution(raw_router_context, "/raw/wait-head").await
}

#[test]
#[timeout("60s")]
async fn disconnect_during_echo_stops_private_execution(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let raw_router_context = &build_raw_router_context(&raw_router_context.user.deps).await;
    disconnect_stops_private_execution(raw_router_context, "/raw/echo").await
}

#[test]
#[timeout("60s")]
async fn disconnect_during_slow_output_stops_private_execution(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let raw_router_context = &build_raw_router_context(&raw_router_context.user.deps).await;
    disconnect_stops_private_execution(raw_router_context, "/raw/slow").await
}

/// Starts a chunked POST to `path` on a raw connection, waits for its private execution to
/// start, drops the connection and checks that the execution stops.
async fn disconnect_stops_private_execution(
    raw_router_context: &HttpTestContext,
    path: &str,
) -> anyhow::Result<()> {
    let before = raw_router_context
        .ephemeral_agents("RawHttpRouter", 10_000, true)
        .await?;
    let mut socket =
        TcpStream::connect(("127.0.0.1", raw_router_context.base_url.port().unwrap())).await?;
    socket
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: {}\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n",
                raw_router_context.host_header.to_str()?
            )
            .as_bytes(),
        )
        .await?;
    let agent = started_private_execution(raw_router_context, &before)
        .await
        .with_context(|| format!("discovering the private execution for {path}"))?;
    if path != "/raw/wait-head" {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).await?;
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 200 "));
    }
    if path == "/raw/slow" {
        assert!(
            tokio::time::timeout(
                STILL_RUNNING_WINDOW,
                wait_for_stopped(raw_router_context, &agent),
            )
            .await
            .is_err(),
            "the observer must not accept a still-running producer"
        );
    }
    drop(socket);
    wait_for_stopped(raw_router_context, &agent)
        .await
        .with_context(|| format!("stopping the private execution after disconnect from {path}"))?;
    Ok(())
}

#[test]
#[timeout("60s")]
async fn raw_router_h2_reset_stops_private_execution(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let raw_router_context = &build_raw_router_context(&raw_router_context.user.deps).await;
    let before = raw_router_context
        .ephemeral_agents("RawHttpRouter", 10_000, true)
        .await?;
    let host = raw_router_context.host_header.to_str()?;
    let port = raw_router_context.base_url.port().unwrap();
    let socket = TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut client, connection) = h2::client::handshake(socket).await?;
    let connection = tokio::spawn(connection);
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("http://{host}/raw/slow"))
        .body(())?;
    let (response, mut request_body) = client.send_request(request, false)?;
    request_body.send_data(bytes::Bytes::from_static(b"x"), true)?;
    let response = response.await?;
    assert_eq!(response.status(), StatusCode::OK);

    // The response head proves this isolated request's method has started.
    // Do not chase a growing output oplog before sending the reset.
    let agent = new_ephemeral_agent(raw_router_context, &before).await?;
    request_body.send_reset(h2::Reason::CANCEL);
    drop(response);
    let stopped = wait_for_stopped(raw_router_context, &agent).await;
    assert!(
        !connection.is_finished(),
        "reset must not close the HTTP/2 connection"
    );
    connection.abort();
    stopped?;
    Ok(())
}

/// The oplog index at which the `handle` method of `agent` started, or `None` before it starts.
async fn handle_started_at(
    context: &HttpTestContext,
    agent: &OwnedAgentId,
) -> anyhow::Result<Option<OplogIndex>> {
    let client = context
        .user
        .deps
        .worker_service()
        .worker_http_client(&context.user.token)
        .await;
    // Only the initial page is needed to identify this isolated request's method.
    // Fetching all output can chase the producer or spend the deadline on stream payloads.
    let page = client
        .get_oplog(
            &agent.environment_id.0,
            &agent.agent_id.0,
            Some(OplogIndex::INITIAL.as_u64()),
            100,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;
    Ok(page.entries.iter().find_map(|entry| match entry {
        PublicOplogPageEntry::Included(entry)
            if matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "handle")) =>
        {
            Some(entry.oplog_index)
        }
        _ => None,
    }))
}

/// The first ephemeral `RawHttpRouter` agent that is not in `before` and whose `handle` method
/// has started.
async fn started_private_execution(
    context: &HttpTestContext,
    before: &[AgentMetadataDto],
) -> anyhow::Result<OwnedAgentId> {
    within(
        DISCOVERY_DEADLINE,
        "a started private execution",
        poll_until(
            DISCOVERY_DEADLINE,
            POLL_INTERVAL,
            "a started private execution",
            || async move {
                let agents = context
                    .ephemeral_agents("RawHttpRouter", 10_000, false)
                    .await?;
                for agent_id in agents
                    .into_iter()
                    .map(|agent| OwnedAgentId::new(context.env_id, &agent.agent_id))
                    .filter(|agent_id| !before.iter().any(|old| old.agent_id == agent_id.agent_id))
                {
                    if handle_started_at(context, &agent_id).await?.is_some() {
                        return Ok(Ok(agent_id));
                    }
                }
                Ok(Err("no new agent has started its handle method".to_string()))
            },
        ),
    )
    .await?
}

/// The first ephemeral `RawHttpRouter` agent that is not in `before`.
async fn new_ephemeral_agent(
    context: &HttpTestContext,
    before: &[AgentMetadataDto],
) -> anyhow::Result<OwnedAgentId> {
    within(
        DISCOVERY_DEADLINE,
        "a new ephemeral agent",
        poll_until(
            DISCOVERY_DEADLINE,
            POLL_INTERVAL,
            "a new ephemeral agent",
            || async move {
                let agents = context
                    .ephemeral_agents("RawHttpRouter", 10_000, false)
                    .await?;
                Ok(agents
                    .into_iter()
                    .map(|agent| agent.agent_id)
                    .find(|agent_id| !before.iter().any(|old| old.agent_id == *agent_id))
                    .map(|agent_id| OwnedAgentId::new(context.env_id, &agent_id))
                    .ok_or_else(|| "no new ephemeral agent".to_string()))
            },
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("HTTP/2 agent discovery timed out"))?
}

async fn wait_for_stopped(context: &HttpTestContext, agent: &OwnedAgentId) -> anyhow::Result<()> {
    within(
        STOP_DEADLINE,
        format!("private execution {agent} to stop"),
        async {
            let started_at = handle_started_at(context, agent).await?.ok_or_else(|| {
                anyhow::anyhow!("private execution {agent} has no started handle method")
            })?;
            poll_until(
                STOP_DEADLINE,
                POLL_INTERVAL,
                format!("private execution {agent} to stop"),
                || async move {
                    let metadata = context.user.get_worker_metadata(agent).await?;
                    if metadata.last_oplog_index >= started_at
                        && matches!(
                            metadata.status,
                            AgentStatus::Idle
                                | AgentStatus::Interrupted
                                | AgentStatus::Failed
                                | AgentStatus::Exited
                        )
                    {
                        Ok(Ok(()))
                    } else {
                        Ok(Err(format!(
                            "status {:?} at oplog index {:?}, handle started at {started_at:?}",
                            metadata.status, metadata.last_oplog_index
                        )))
                    }
                },
            )
            .await
        },
    )
    .await?
}

#[test]
#[timeout("30s")]
async fn raw_router_cors_preflight_does_not_invoke(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let raw_router_context = &build_raw_router_context(&raw_router_context.user.deps).await;
    let count = || async {
        raw_router_context
            .ephemeral_agents("RawHttpRouter", 100, true)
            .await
            .map(|agents| agents.len())
    };
    let before = count().await?;
    let response = raw_router_context
        .request(Method::OPTIONS, "/raw/echo")
        .header("origin", "https://allowed.test")
        .header("access-control-request-method", "POST")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_no_invocation_receipt(&response);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "https://allowed.test"
    );
    assert_eq!(count().await?, before);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn immutable_router_files_from_registry_blob_storage(
    #[dimension(db)] raw_router_context: &HttpTestContext,
) -> anyhow::Result<()> {
    let context =
        HttpTestContext::builder("golem_it_agent_rpc_rust_release", "golem-it:agent-rpc-rust")
            .agents(["StaticHttpRouter"])
            .files(
                "StaticHttpRouter",
                vec![
                    IFSEntry {
                        source_path: "initial-file-system/files/foo.txt".into(),
                        target_path: CanonicalFilePath::from_abs_str("/assets/asset.txt")
                            .map_err(anyhow::Error::msg)?,
                        permissions: AgentFilePermissions::ReadOnly,
                    },
                    IFSEntry {
                        source_path: "initial-file-system/files/baz.txt".into(),
                        target_path: CanonicalFilePath::from_abs_str("/assets/private.txt")
                            .map_err(anyhow::Error::msg)?,
                        permissions: AgentFilePermissions::ReadWrite,
                    },
                ],
            )
            .build(&raw_router_context.user.deps)
            .await?;
    let etag = format!("\"blake3-{}\"", blake3::hash(b"foo\n").to_hex());
    for (method, path, range, condition, status, length, expected) in [
        (
            Method::GET,
            "/raw/static/asset.txt",
            None,
            None,
            200,
            Some("4"),
            b"foo\n".as_slice(),
        ),
        (
            Method::GET,
            "/raw/favicon",
            None,
            None,
            200,
            Some("4"),
            b"foo\n".as_slice(),
        ),
        (
            Method::GET,
            "/raw/static/asset.txt",
            Some("bytes=1-2"),
            None,
            206,
            Some("2"),
            b"oo".as_slice(),
        ),
        (
            Method::HEAD,
            "/raw/static/asset.txt",
            Some("bytes=99-"),
            None,
            200,
            Some("4"),
            b"".as_slice(),
        ),
        (
            Method::GET,
            "/raw/static/asset.txt",
            Some("bytes=99-"),
            Some(etag.as_str()),
            304,
            None,
            b"".as_slice(),
        ),
        (
            Method::GET,
            "/raw/static/asset.txt",
            Some("bytes=4-"),
            None,
            416,
            Some("0"),
            b"".as_slice(),
        ),
        (
            Method::GET,
            "/raw/static/asset.txt/",
            None,
            None,
            403,
            Some("0"),
            b"".as_slice(),
        ),
        (
            Method::GET,
            "/raw/static/",
            None,
            None,
            403,
            Some("0"),
            b"".as_slice(),
        ),
    ] {
        let mut request = context
            .request(method, path)
            .header("origin", "https://allowed.test");
        if let Some(range) = range {
            request = request.header("range", range);
        }
        if let Some(condition) = condition {
            request = request.header("if-none-match", condition);
        }
        let response = request.send().await?;
        assert_eq!(response.status().as_u16(), status, "{path}");
        assert_eq!(
            response
                .headers()
                .get("content-length")
                .map(|v| v.to_str().unwrap()),
            length,
            "{path}"
        );
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "https://allowed.test"
        );
        assert!(!response.headers().contains_key("x-echo-path"));
        assert_no_invocation_receipt(&response);
        if status != 403 {
            assert_eq!(response.headers()["etag"], etag);
            assert_eq!(response.headers()["cache-control"], "no-cache");
        }
        if status == 200 || status == 206 {
            assert_eq!(response.headers()["content-type"], "text/plain");
            assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        }
        assert_eq!(response.bytes().await?.as_ref(), expected, "{path}");
    }
    let (_, agents) = context
        .user
        .get_workers_metadata(
            &context.env_id,
            &AgentTypeName("StaticHttpRouter".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    assert!(
        agents.is_empty(),
        "Static requests created an executor agent"
    );
    for (method, path) in [
        (Method::GET, "/raw/static/private.txt"),
        (Method::GET, "/raw/static/missing.txt"),
        (Method::HEAD, "/raw/static/private.txt"),
        (Method::HEAD, "/raw/static/missing.txt"),
        (Method::POST, "/raw/static/asset.txt"),
    ] {
        let response = context.request(method, path).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-echo-path"], path);
        assert!(!response.headers().contains_key("etag"));
        assert_invocation_receipt(&context, &response).await?;
        assert!(response.bytes().await?.is_empty());
    }
    Ok(())
}
