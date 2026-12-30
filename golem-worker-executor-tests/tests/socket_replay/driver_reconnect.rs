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

//! Real drivers recover from the connection loss that replay reports. A line-protocol client
//! sends three requests on one connection and is crashed while it waits for the reply to the
//! second one. Replay returns the first exchange from the oplog, and the wait for the second
//! reply fails with the connection loss. The driver sees the raw error of its socket API,
//! connects again and sends the second request again. The peer answers it there, so it never
//! sees a request twice that it already answered.
//!
//! The clients connect to `localhost`, and their only network grant names `localhost` with the
//! peer's port: each connect passes the grant only through the link that the client's own
//! lookup of `localhost` made. The `node:dns` `lookup` of the JavaScript runtime answers
//! `localhost` without the host, so the `node:net` clients pass a `lookup` that resolves the
//! name with `dns.resolve4`. The Rust `std::net` and TypeScript `node:net` agents are tested
//! here; the `node:net` tool script is tested with the other built-in Node tool tests.

use super::*;
use golem_common::model::card::owner::{EmptyOwnerPattern, PolymorphicEmptyOwnerPattern};
use golem_common::model::card::{
    NetworkResourcePattern, PolymorphicClassPermissionPattern, PolymorphicPermissionPattern,
    ResourcePattern,
};
use golem_common::model::component::AgentTypeInitialPermissions;
use golem_test_framework::oplog::OplogShape;
use serde::Deserialize;
use test_r::{test, timeout};

const LINE_CLIENT: &str = "LineClient";
pub(crate) const REQUESTS: [&str; 3] = ["request-1", "request-2", "request-3"];
/// The request whose reply the peer holds back on the first connection.
pub(crate) const HELD: &str = REQUESTS[1];
/// The host that the clients connect to and that their network grant names.
pub(crate) const HOST: &str = "localhost";

/// The P2 host call in which a `std::net` read of a reply waits. wasi-libc reads with the
/// non-blocking `read` and, when it returns no bytes, waits for the stream in `poll`. The peer
/// read the held request after the client connected, so a pending `poll` then waits for the
/// reply.
const STD_NET_RECEIVE: &str = "io::poll::poll";
/// The P3 host call in which a `node:net` receive waits.
pub(crate) const NODE_NET_RECEIVE: &str = "sockets::types::tcp-socket::receive-chunk";

/// The error that `node:net` reports for a receive on a connection that replay lost.
pub(crate) const NODE_NET_RECEIVE_LOSS: &str = "EPIPE: receive failed: ErrorCode::ConnectionBroken";

/// What a line client reports for one session.
#[derive(Debug, Default, PartialEq, FromSchema, Deserialize)]
pub(crate) struct LineSession {
    pub(crate) replies: Vec<String>,
    pub(crate) errors: Vec<String>,
    pub(crate) connections: u32,
}

/// A peer that answers every line except the first copy of [`HELD`].
pub(crate) async fn line_peer() -> anyhow::Result<TcpPeer> {
    TcpPeer::start(b"", Reply::Lines { held: HELD }).await
}

/// Replaces the network grants of `permissions` with one grant of [`HOST`] on `port`, so a
/// connect to the loopback address passes only through a hostname link.
pub(crate) fn grant_only_localhost(permissions: &mut AgentTypeInitialPermissions, port: u16) {
    let grants = &mut permissions.lower_bound.positive;
    let recipient = grants
        .iter()
        .find_map(|grant| match grant {
            PolymorphicPermissionPattern::Network(network) => Some(network.recipient.clone()),
            _ => None,
        })
        .expect("the default permissions grant network access");
    grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Network(_)));
    grants.push(PolymorphicPermissionPattern::Network(
        PolymorphicClassPermissionPattern {
            owner: PolymorphicEmptyOwnerPattern::Concrete(EmptyOwnerPattern),
            recipient,
            verb: None,
            resource: NetworkResourcePattern::parse_resource(&format!("{HOST}:{port}"))
                .expect("valid hostname grant"),
        },
    ));
}

/// Waits until the client waits for the reply to [`HELD`]: the peer read the held request on
/// the first connection, and the latest `receive` call in the oplog of `worker_id` has no
/// terminal. The peer alone does not prove it, because the request is on the wire before the
/// client starts to read. Returns the index of the `Start` of the pending receive.
pub(crate) async fn wait_for_the_pending_reply(
    peer: &TcpPeer,
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    receive: &str,
) -> anyhow::Result<OplogIndex> {
    peer.wait_until("the held request arrives", |connections| {
        connections.len() == 1 && connections[0].lines() == REQUESTS[..2]
    })
    .await?;
    poll_until(
        WAIT,
        POLL_INTERVAL,
        "the receive of the held reply",
        || async {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            Ok(match oplog.starts_of(receive).last() {
                Some(start) if oplog.call(start.oplog_index).terminal_count() == 0 => {
                    Ok(start.oplog_index)
                }
                _ => Err(oplog.describe()),
            })
        },
    )
    .await
}

/// Waits until the oplog of `worker_id` is a settled history, and returns it. Replay completes
/// the receive that the crash interrupted with the lost connection, so no exception applies.
pub(crate) async fn assert_settled_history(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    poll_until(WAIT, POLL_INTERVAL, "a settled history", || async {
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        Ok(match OplogShape::of(&oplog).ensure_settled() {
            Ok(()) => Ok(oplog),
            Err(error) => Err(error.to_string()),
        })
    })
    .await
}

/// The checks of the testing plan on the session that a client reported and on what the peer
/// saw. `error` is the raw error of the client's socket API for the lost connection.
pub(crate) async fn assert_the_driver_reconnected_once(
    session: &LineSession,
    error: &str,
    peer: &TcpPeer,
) -> anyhow::Result<()> {
    // The workflow completes.
    assert_eq!(
        session.replies,
        REQUESTS.map(|request| format!("ok {request}")),
        "one reply per request"
    );

    // The driver gets the error of the lost connection and reconnects once.
    assert_eq!(
        session.errors,
        vec![error.to_string()],
        "the only error is the one of the lost connection"
    );
    assert_eq!(
        session.connections, 2,
        "one connection before the crash and one after"
    );
    peer.wait_until("the client closes the second connection", |connections| {
        connections.len() == 2 && connections.iter().all(|connection| connection.closed)
    })
    .await?;

    // The peer never sees a completed request twice.
    let connections = peer.connections();
    let mut completed = Vec::<String>::new();
    for (index, connection) in connections.iter().enumerate() {
        for line in connection.lines() {
            assert!(
                !completed.contains(&line),
                "connection {index} sends {line} again after the peer answered it: {connections:?}"
            );
        }
        completed.extend(connection.answered.iter().cloned());
    }
    assert_eq!(completed, REQUESTS, "the peer answers each request once");
    assert_eq!(
        connections[0].lines(),
        REQUESTS[..2],
        "replay does not send the first request again"
    );
    assert_eq!(
        connections[1].lines(),
        REQUESTS[1..],
        "the second connection resends only the request without a reply"
    );
    Ok(())
}

/// A started `LineClient` agent whose only network grant is [`HOST`] on the peer's port.
struct LineClientAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl LineClientAgent {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component: &PrecompiledComponent,
        peer: &TcpPeer,
        name: &str,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(deps, context, sockets()).await?;
        let port = peer.port;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .update_agent_provision_config(LINE_CLIENT, |config| {
                grant_only_localhost(&mut config.initial_permissions, port)
            })
            .store()
            .await?;
        let agent_id = agent_key!(LINE_CLIENT, name);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let agent = Self {
            executor,
            component,
            agent_id,
            worker_id,
        };
        // The TypeScript runtime starts far slower than the peer waits for a request. An empty
        // session returns once the agent runs and opens no connection.
        let empty = agent
            .executor
            .invoke_and_await_agent(
                &agent.component,
                &agent.agent_id,
                "exchange",
                data_value!(HOST.to_string(), port, Vec::<String>::new()),
            )
            .await?
            .into_typed::<Result<LineSession, String>>()?;
        assert_eq!(empty, Ok(LineSession::default()), "an empty session");
        assert!(
            peer.connections().is_empty(),
            "an empty session connects to nobody"
        );
        Ok(agent)
    }

    /// Runs the session against `peer` and crashes the agent while its `receive` of the held
    /// reply is pending. Returns the session that the client reports after the recovery.
    async fn exchange_with_a_crash(
        &self,
        peer: &TcpPeer,
        receive: &str,
    ) -> anyhow::Result<LineSession> {
        let exchange = {
            let executor = self.executor.clone();
            let component = self.component.clone();
            let agent_id = self.agent_id.clone();
            let params = data_value!(
                HOST.to_string(),
                peer.port,
                REQUESTS.map(str::to_string).to_vec()
            );
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, "exchange", params)
                    .await
            })
        };
        wait_for_the_pending_reply(peer, &self.executor, &self.worker_id, receive).await?;
        self.executor.simulated_crash(&self.worker_id).await?;
        let session = exchange
            .await??
            .into_typed::<Result<LineSession, String>>()?;
        session.map_err(anyhow::Error::msg)
    }
}

#[test]
#[timeout("3m")]
async fn rust_std_net_client_reconnects_after_a_crash_between_request_and_reply(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = line_peer().await?;
    let agent = LineClientAgent::start(
        deps,
        &context,
        host_api_tests,
        &peer,
        "rust-std-net-reconnect",
    )
    .await?;

    let session = agent.exchange_with_a_crash(&peer, STD_NET_RECEIVE).await?;

    // wasi-libc reports a failed P2 stream operation as `EIO`, whatever the socket error was.
    assert_the_driver_reconnected_once(
        &session,
        "InputOutputError: I/O error (os error 29)",
        &peer,
    )
    .await?;
    assert_settled_history(&agent.executor, &agent.worker_id).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn ts_node_net_client_reconnects_after_a_crash_between_request_and_reply(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = line_peer().await?;
    let agent =
        LineClientAgent::start(deps, &context, agent_sdk_ts, &peer, "ts-node-net-reconnect")
            .await?;

    let session = agent.exchange_with_a_crash(&peer, NODE_NET_RECEIVE).await?;

    assert_the_driver_reconnected_once(&session, NODE_NET_RECEIVE_LOSS, &peer).await?;
    assert_settled_history(&agent.executor, &agent.worker_id).await?;
    Ok(())
}
