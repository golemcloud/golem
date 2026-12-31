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

//! Preview 3 TCP sockets across a crash and a replay.

use super::*;
use golem_test_framework::dsl::{poll_until, spin_until, within};
use golem_test_framework::oplog::{Calls, Count, OplogRules, Terminals};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// A P3 TCP socket kept across invocations: after a reconstruction, replay returns the bytes the
/// earlier invocations received without reconnecting, and the next live read on that connection
/// fails with `connection-broken`. The native connection from before the crash is closed.
#[test]
#[timeout("3m")]
async fn p3_tcp_socket_kept_across_invocations_is_lost_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"abcdef", Reply::Silent).await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "p3-tcp-kept").await?;

    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    let first: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 3u32))
        .await?;
    assert_eq!(first, Ok(b"abc".to_vec()));
    let second: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 3u32))
        .await?;
    assert_eq!(second, Ok(b"def".to_vec()));
    assert_eq!(peer.connections().len(), 1);

    session.restart_executor().await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(
        log,
        vec![received("a", b"abc"), received("a", b"def")],
        "replay returns the recorded chunks"
    );
    peer.wait_until(
        "the connection from before the crash closes",
        |connections| connections.len() == 1 && connections[0].closed,
    )
    .await?;

    let after: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 1u32))
        .await?;
    assert_eq!(
        after,
        Err("ErrorCode::ConnectionBroken".to_string()),
        "the next live read on the old connection reports the loss"
    );
    assert_eq!(
        peer.connections().len(),
        1,
        "Golem never recreates the connection"
    );
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::connect")
            .await?,
        1
    );
    session.finish().await
}

#[test]
#[timeout("3m")]
async fn g2_send_on_a_replayed_connection_reports_connection_broken(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "g2").await?;
    let connected: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    assert_eq!(connected, Ok(()));
    let duplicate: Result<(), String> = session
        .call("p3_tcp_receive_again", data_value!("a".to_string()))
        .await?;
    assert_eq!(duplicate, Err("ErrorCode::InvalidState".to_string()));
    session.restart_executor().await?;
    let sent: Result<(), String> = session
        .call("p3_tcp_send", data_value!("a".to_string(), b"x".to_vec()))
        .await?;
    assert_eq!(
        sent,
        Err("1 bytes were not accepted: Err(\"ErrorCode::ConnectionBroken\")".to_string())
    );
    let received: Result<(), String> = session
        .call("p3_tcp_receive_again", data_value!("a".to_string()))
        .await?;
    assert_eq!(received, Err("ErrorCode::ConnectionBroken".to_string()));
    assert_eq!(peer.connections().len(), 1);
    assert!(peer.connections()[0].received.is_empty());
    session.finish().await
}

#[test]
#[timeout("3m")]
async fn g3_getters_are_equal_before_and_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "g3").await?;
    let connected: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    assert_eq!(connected, Ok(()));
    let before: Result<(String, String), String> = session
        .call("p3_tcp_addresses", data_value!("a".to_string()))
        .await?;
    assert!(before.is_ok(), "{before:?}");
    session.restart_executor().await?;
    let after: Result<(String, String), String> = session
        .call("p3_tcp_addresses", data_value!("a".to_string()))
        .await?;
    assert_eq!(after, before);
    assert_eq!(peer.connections().len(), 1);
    session.finish().await
}

#[test]
#[timeout("3m")]
async fn p3_tcp_bind_and_configured_options_replay_without_native_bind(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "tcp-bind").await?;
    let bound: Result<(), String> = session
        .call("p3_tcp_bind", data_value!("a".to_string(), 0u16))
        .await?;
    assert_eq!(bound, Ok(()));
    let before: Result<(String, Vec<u64>), String> = session
        .call("p3_tcp_bound_state", data_value!("a".to_string()))
        .await?;
    let (address, options) = before
        .as_ref()
        .map_err(|error| anyhow::anyhow!(error.clone()))?;
    let address: SocketAddr = address.parse()?;
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0);
    assert_eq!(&options[..5], &[1, 3_000_000_000, 4_000_000_000, 7, 42]);
    for expected in [51u8, 42] {
        let changed: Result<u8, String> = session
            .call(
                "p3_tcp_hop_limit",
                data_value!("a".to_string(), Some(expected)),
            )
            .await?;
        assert_eq!(changed, Ok(expected));
        let cached: Result<u8, String> = session
            .call("p3_tcp_hop_limit", data_value!("a".to_string(), None::<u8>))
            .await?;
        assert_eq!(cached, Ok(expected));
    }
    session.restart_executor().await?;
    // Occupy the recorded endpoint before reconstruction. Replaying bind must not touch it.
    let _occupied = spin_until(WAIT, "the recorded endpoint to be free", || async {
        match TcpListener::bind(address).await {
            Ok(listener) => Ok(Ok(listener)),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                Ok(Err("the address is in use".to_string()))
            }
            Err(error) => Err(error.into()),
        }
    })
    .await?;
    let after: Result<(String, Vec<u64>), String> = session
        .call("p3_tcp_bound_state", data_value!("a".to_string()))
        .await?;
    assert_eq!(after, before);
    let listen: Result<(), String> = session
        .call("p3_tcp_listen", data_value!("a".to_string()))
        .await?;
    assert_eq!(listen, Err("ErrorCode::ConnectionBroken".to_string()));
    let after_listen: Result<(String, Vec<u64>), String> = session
        .call("p3_tcp_bound_state", data_value!("a".to_string()))
        .await?;
    assert_eq!(after_listen, before);
    let changed: Result<u8, String> = session
        .call("p3_tcp_hop_limit", data_value!("a".to_string(), Some(63u8)))
        .await?;
    assert_eq!(changed, Ok(63));
    assert_eq!(session.starts("sockets::types::tcp-socket::bind").await?, 1);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let connect: Result<(), String> = session
        .call(
            "p3_tcp_connect_existing",
            data_value!("a".to_string(), peer.port),
        )
        .await?;
    assert_eq!(connect, Err("ErrorCode::ConnectionBroken".to_string()));
    assert!(peer.connections().is_empty());
    session.finish().await
}

#[test]
#[timeout("3m")]
async fn p3_failed_tcp_connect_preserves_closed_state_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "tcp-refused").await?;
    let bound: Result<(), String> = session
        .call("p3_tcp_bind", data_value!("a".to_string(), 0u16))
        .await?;
    assert_eq!(bound, Ok(()));
    let unused = TcpListener::bind("127.0.0.1:0").await?;
    let port = unused.local_addr()?.port();
    drop(unused);
    let result: Result<(), String> = session
        .call(
            "p3_tcp_connect_existing",
            data_value!("a".to_string(), port),
        )
        .await?;
    assert_eq!(result, Err("ErrorCode::ConnectionRefused".to_string()));
    let before: Result<(String, String), String> = session
        .call("p3_tcp_addresses", data_value!("a".to_string()))
        .await?;
    assert_eq!(before, Err("ErrorCode::ConnectionRefused".to_string()));
    for value in [None, Some(51u8)] {
        let option: Result<u8, String> = session
            .call("p3_tcp_hop_limit", data_value!("a".to_string(), value))
            .await?;
        assert_eq!(option, Err("ErrorCode::ConnectionRefused".to_string()));
    }
    session.restart_executor().await?;
    let after: Result<(String, String), String> = session
        .call("p3_tcp_addresses", data_value!("a".to_string()))
        .await?;
    assert_eq!(after, before);
    for value in [None, Some(63u8)] {
        let option: Result<u8, String> = session
            .call("p3_tcp_hop_limit", data_value!("a".to_string(), value))
            .await?;
        assert_eq!(option, Err("ErrorCode::ConnectionRefused".to_string()));
    }
    let receive: Result<(), String> = session
        .call("p3_tcp_receive_again", data_value!("a".to_string()))
        .await?;
    assert_eq!(receive, Err("ErrorCode::ConnectionRefused".to_string()));
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::connect")
            .await?,
        1
    );
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let reconnect: Result<(), String> = session
        .call(
            "p3_tcp_connect_existing",
            data_value!("a".to_string(), peer.port),
        )
        .await?;
    assert_eq!(reconnect, Err("ErrorCode::InvalidState".to_string()));
    assert!(peer.connections().is_empty());
    session.finish().await
}

/// A P3 TCP receive that waits on a silent peer when the agent crashes: recovery replays the
/// completed receives from the oplog and completes the waiting one with `connection-broken`
/// under its original `Start`, without a new connection.
#[test]
#[timeout("3m")]
async fn p3_tcp_receive_in_flight_at_a_crash_completes_with_connection_broken(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"abc", Reply::Silent).await?;
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-in-flight",
    )
    .await?;
    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    let first: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 3u32))
        .await?;
    assert_eq!(first, Ok(b"abc".to_vec()));
    let chunks_before = session
        .starts("sockets::types::tcp-socket::receive-chunk")
        .await?;

    let waiting = {
        let executor = session.executor().clone();
        let component = session.component.clone();
        let agent_id = session.agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "p3_tcp_receive",
                    data_value!("a".to_string(), 1u32),
                )
                .await
        })
    };
    // The waiting read has its own chunk Start once the guest asked for more bytes.
    within(WAIT, "the read to start waiting", async {
        loop {
            session
                .executor()
                .commit_oplog(&session.worker_id.agent_id)
                .await?;
            if session
                .starts("sockets::types::tcp-socket::receive-chunk")
                .await?
                > chunks_before
                && session
                    .executor()
                    .get_worker_metadata(&session.worker_id)
                    .await?
                    .status
                    == golem_common::model::AgentStatus::Running
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;

    session
        .executor()
        .simulated_crash(&session.worker_id)
        .await?;
    let result = waiting.await??.into_typed::<Result<Vec<u8>, String>>()?;
    assert_eq!(result, Err("ErrorCode::ConnectionBroken".to_string()));
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, vec![received("a", b"abc")]);
    peer.wait_until(
        "the connection from before the crash closes",
        |connections| connections.len() == 1 && connections[0].closed,
    )
    .await?;
    assert_eq!(peer.connections().len(), 1, "no new connection");
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::receive-chunk")
            .await?,
        chunks_before + 1,
        "the waiting read keeps its one Start"
    );
    session.finish().await
}

/// Two P3 TCP sockets whose receives interleave, starting with the socket connected second.
/// Replay hands each recorded chunk back to its own socket, in the original order.
#[test]
#[timeout("3m")]
async fn p3_tcp_interleaved_receives_replay_to_their_own_sockets(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let upper = TcpPeer::start(b"ABC", Reply::Silent).await?;
    let lower = TcpPeer::start(b"xyz", Reply::Silent).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-interleaved",
    )
    .await?;

    let _: Result<(), String> = session
        .call(
            "p3_tcp_connect",
            data_value!("upper".to_string(), upper.port),
        )
        .await?;
    let _: Result<(), String> = session
        .call(
            "p3_tcp_connect",
            data_value!("lower".to_string(), lower.port),
        )
        .await?;
    let result: Result<(Vec<u8>, Vec<u8>), String> = session
        .call(
            "p3_tcp_receive_interleaved",
            data_value!("lower".to_string(), "upper".to_string(), 3u32),
        )
        .await?;
    assert_eq!(result, Ok((b"xyz".to_vec(), b"ABC".to_vec())));
    let expected = vec![
        received("lower", b"x"),
        received("upper", b"A"),
        received("lower", b"y"),
        received("upper", b"B"),
        received("lower", b"z"),
        received("upper", b"C"),
    ];
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, expected);

    session.restart_executor().await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, expected);
    assert_eq!(upper.connections().len(), 1);
    assert_eq!(lower.connections().len(), 1);
    session.finish().await
}

/// An automatic snapshot taken while a P3 TCP connection is open reloads the agent from it: the
/// peer sees the connection close, and the agent goes on with the state its load hook restored.
/// The next request reconnects, and a crash after that recovers from the snapshot without a
/// divergence and without sending again.
#[test]
#[timeout("3m")]
async fn an_automatic_snapshot_with_an_open_p3_tcp_connection_reloads_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Fixed("pong 1")).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets_and_snapshots(),
        "p3-tcp-reload",
    )
    .await?;
    let first: u32 = session.call("mark", data_value!()).await?;
    assert_eq!(first, 1);
    let before_connect = session.wait_for_snapshot_after_call("mark").await?;

    let connected: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    assert_eq!(connected, Ok(()));
    session.wait_for_snapshot_after(before_connect).await?;

    // The reload after the snapshot of the connect.
    peer.wait_until("the reload closes the connection", |connections| {
        connections.len() == 1 && connections[0].closed
    })
    .await?;
    let mark: u32 = session.call("mark", data_value!()).await?;
    assert_eq!(
        mark, 1,
        "the reloaded agent has only the state that its load hook restored"
    );
    let receive: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 1u32))
        .await?;
    assert_eq!(receive, Err("slot a holds no P3 TCP socket".to_string()));

    // The next request reconnects.
    let response: Result<Vec<u8>, String> = session
        .call(
            "p3_tcp_conversation",
            data_value!(peer.port, b"ping-5c1d\n".to_vec()),
        )
        .await?;
    assert_eq!(response, Ok(b"pong 1\n".to_vec()));

    // A crash after that recovers from the snapshot, with no divergence and no repeated send.
    session.restart_executor().await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, vec![received("conversation", b"pong 1\n")]);
    assert_eq!(
        session
            .executor()
            .rejected_automatic_snapshots(&session.worker_id.agent_id)
            .await?,
        Default::default(),
        "recovery from the snapshots taken with an open connection does not diverge"
    );
    assert_eq!(
        peer.connections(),
        vec![
            Connection {
                received: Vec::new(),
                closed: true,
            },
            Connection {
                received: b"ping-5c1d\n".to_vec(),
                closed: true,
            },
        ],
        "the recovery neither connects nor sends again"
    );
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::connect")
            .await?,
        2
    );
    session.finish().await
}

/// Control: an agent without open sockets takes its automatic snapshots without a reload.
#[test]
#[timeout("3m")]
async fn an_automatic_snapshot_without_open_sockets_does_not_reload_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets_and_snapshots(),
        "p3-tcp-no-reload",
    )
    .await?;

    let first: u32 = session.call("mark", data_value!()).await?;
    assert_eq!(first, 1);
    session.wait_for_snapshot_after_call("mark").await?;
    let second: u32 = session.call("mark", data_value!()).await?;
    assert_eq!(
        second, 2,
        "the agent keeps the state that its snapshot does not hold"
    );
    session.finish().await
}

/// A snapshot-based manual update accepts an open P3 TCP connection, because the old instance
/// never runs again. The update keeps the receive history through the save and load hooks, the
/// old connection closes, and the new revision reconnects.
#[test]
#[timeout("3m")]
async fn a_manual_update_with_an_open_p3_tcp_connection_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let kept = TcpPeer::start(b"abc", Reply::Silent).await?;
    let next = TcpPeer::start(b"", Reply::Fixed("pong 1")).await?;
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-manual-update",
    )
    .await?;

    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), kept.port))
        .await?;
    let first: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 3u32))
        .await?;
    assert_eq!(first, Ok(b"abc".to_vec()));

    let target = session
        .executor()
        .update_component(&session.component.id, "golem_it_host_api_tests_release")
        .await?;
    session
        .executor()
        .manual_update_worker(&session.worker_id, target.revision, false)
        .await?;
    assert_eq!(session.update_outcome(0).await?, Ok(()));
    kept.wait_until("the update closes the old connection", |connections| {
        connections.len() == 1 && connections[0].closed
    })
    .await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, vec![received("a", b"abc")]);

    let response: Result<Vec<u8>, String> = session
        .call(
            "p3_tcp_conversation",
            data_value!(next.port, b"ping\n".to_vec()),
        )
        .await?;
    assert_eq!(
        response,
        Ok(b"pong 1\n".to_vec()),
        "the new revision reconnects"
    );
    assert_eq!(kept.connections().len(), 1);
    session.finish().await
}

/// A reload whose snapshot does not load rejects it, and the start falls back to the earlier
/// snapshot and replays the connect after it. The replayed receive stream has no connection, so
/// the next read completes with `connection-broken`, and Golem does not reconnect.
#[test]
#[timeout("3m")]
async fn a_rejected_reload_snapshot_loses_the_open_p3_tcp_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"abc", Reply::Silent).await?;
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets_and_snapshots(),
        "p3-tcp-rejected-reload",
    )
    .await?;
    let () = session
        .call("fail_loads_with_open_sockets", data_value!())
        .await?;
    session
        .wait_for_snapshot_after_call("fail_loads_with_open_sockets")
        .await?;

    let connected: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    assert_eq!(connected, Ok(()));
    let rejected = poll_until(WAIT, POLL_INTERVAL, "a rejected snapshot", || async {
        let rejected = session
            .executor()
            .rejected_automatic_snapshots(&session.worker_id.agent_id)
            .await?;
        Ok(if rejected.is_empty() {
            Err("no rejected snapshot".to_string())
        } else {
            Ok(rejected)
        })
    })
    .await?;
    assert_eq!(rejected.len(), 1);
    peer.wait_until("the reload closes the connection", |connections| {
        connections.len() == 1 && connections[0].closed
    })
    .await?;

    let receive: Result<Vec<u8>, String> = session
        .call("p3_tcp_receive", data_value!("a".to_string(), 3u32))
        .await?;
    assert_eq!(
        receive,
        Err("ErrorCode::ConnectionBroken".to_string()),
        "the replayed connection is lost"
    );
    assert_eq!(peer.connections().len(), 1, "Golem never reconnects");
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::connect")
            .await?,
        1
    );
    let closed: bool = session.call("close", data_value!("a".to_string())).await?;
    assert!(closed);
    session.finish().await
}

/// A live P3 TCP send delivers each byte to the peer once and records only byte counts. Replay
/// of the completed conversation neither connects nor sends again.
#[test]
#[timeout("3m")]
async fn p3_tcp_completed_conversation_replays_without_contacting_the_peer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Fixed("pong 1")).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-conversation",
    )
    .await?;

    let response: Result<Vec<u8>, String> = session
        .call(
            "p3_tcp_conversation",
            data_value!(peer.port, b"ping-7f3a\n".to_vec()),
        )
        .await?;
    assert_eq!(response, Ok(b"pong 1\n".to_vec()));
    peer.wait_until("the agent closes its connection", |connections| {
        connections.iter().all(|connection| connection.closed)
    })
    .await?;
    assert!(
        !oplog_shows(&session, b"ping-7f3a").await?,
        "a P3 TCP send records no bytes"
    );
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::send-chunk")
            .await?,
        1
    );

    session.restart_executor().await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(
        log,
        vec![received("conversation", b"pong 1\n")],
        "replay returns the recorded bytes"
    );
    assert_eq!(
        peer.connections(),
        vec![Connection {
            received: b"ping-7f3a\n".to_vec(),
            answered: Vec::new(),
            closed: true,
        }],
        "replay neither connects nor sends again"
    );

    // The next conversation is live and opens the second connection.
    let response: Result<Vec<u8>, String> = session
        .call(
            "p3_tcp_conversation",
            data_value!(peer.port, b"again\n".to_vec()),
        )
        .await?;
    assert_eq!(response, Ok(b"pong 1\n".to_vec()));
    assert_eq!(peer.connections().len(), 2);
    assert_eq!(peer.connections()[1].received, b"again\n".to_vec());
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::connect")
            .await?,
        2
    );
    session.finish().await
}

/// G4 and G1 on one pooled connection. A send stream kept open across invocations does not hold
/// them: the parked send parent leaves the agent idle, so each call returns well before the
/// tail-work deadline. After a restart, replay drains exactly the recorded writes, the next write
/// is refused, and the send completes with `connection-broken`. Each byte reaches the peer once.
#[test]
#[timeout("5m")]
async fn p3_tcp_send_kept_across_invocations_is_lost_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-send-kept",
    )
    .await?;
    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;

    let quick = Duration::from_secs(10);
    let opened = within(
        quick,
        "opening the send stream held the invocation",
        session.call::<Result<(), String>>("p3_tcp_open_send", data_value!("a".to_string())),
    )
    .await??;
    assert_eq!(opened, Ok(()));
    for part in [b"one".to_vec(), b"two".to_vec()] {
        let written = within(
            quick,
            "a write held the invocation",
            session.call::<Result<u32, String>>("p3_tcp_write", data_value!("a".to_string(), part)),
        )
        .await??;
        assert_eq!(written, Ok(3));
    }
    peer.wait_until("both writes arrive", |connections| {
        connections.len() == 1 && connections[0].received == b"onetwo"
    })
    .await?;
    assert!(!oplog_shows(&session, b"onetwo").await?);

    session.restart_executor().await?;
    let written: Result<u32, String> = session
        .call(
            "p3_tcp_write",
            data_value!("a".to_string(), b"three".to_vec()),
        )
        .await?;
    assert_eq!(
        written,
        Ok(0),
        "the live write after replay is not accepted"
    );
    let closed: Result<(), String> = session
        .call("p3_tcp_close_send", data_value!("a".to_string()))
        .await?;
    assert_eq!(closed, Err("ErrorCode::ConnectionBroken".to_string()));
    peer.wait_until(
        "the connection from before the restart closes",
        |connections| connections.len() == 1 && connections[0].closed,
    )
    .await?;
    assert_eq!(peer.connections()[0].received, b"onetwo".to_vec());
    assert_eq!(
        session
            .starts("sockets::types::tcp-socket::send-chunk")
            .await?,
        3,
        "two replayed writes and the refused one"
    );
    session.finish().await
}

/// G1 across a crash inside an open send. The first part is sent live; the agent crashes during
/// the pause. Recovery drains the recorded first part without sending it again, and the second
/// part, written live after replay, is refused instead of being accepted and dropped.
#[test]
#[timeout("3m")]
async fn p3_tcp_send_open_at_a_crash_refuses_live_writes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-send-crash",
    )
    .await?;
    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    let call = {
        let executor = session.executor().clone();
        let component = session.component.clone();
        let agent_id = session.agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "p3_tcp_send_with_pause",
                    data_value!(
                        "a".to_string(),
                        b"first".to_vec(),
                        3000u64,
                        b"second".to_vec()
                    ),
                )
                .await
        })
    };
    peer.wait_until("the first part arrives", |connections| {
        connections.len() == 1 && connections[0].received == b"first"
    })
    .await?;
    session
        .executor()
        .simulated_crash(&session.worker_id)
        .await?;
    let result = call.await??.into_typed::<Result<(), String>>()?;
    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.contains("6 bytes were not accepted")),
        "the live write after replay must not be accepted: {result:?}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(peer.connections().len(), 1, "no new connection");
    assert_eq!(peer.connections()[0].received, b"first".to_vec());
    session.finish().await
}

/// A guest that drops its socket right after opening the send stream. The stream owns the
/// connection, so the bytes written afterwards reach the peer. The `send` import takes the native
/// stream before it returns, while the task commits the parent `Start` later. Replay of the
/// completed send neither reconnects nor needs the dropped socket.
#[test]
#[timeout("3m")]
async fn p3_tcp_send_survives_dropping_the_socket(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-send-dropped-socket",
    )
    .await?;
    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    let sent: Result<(), String> = session
        .call(
            "p3_tcp_send_after_dropping_socket",
            data_value!("a".to_string(), b"after-drop-9c1e".to_vec()),
        )
        .await?;
    assert_eq!(sent, Ok(()));
    peer.wait_until(
        "the bytes arrive and the connection closes",
        |connections| connections.len() == 1 && connections[0].closed,
    )
    .await?;
    assert_eq!(peer.connections()[0].received, b"after-drop-9c1e".to_vec());

    session.restart_executor().await?;
    let _: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert!(
        !session
            .oplog()
            .await?
            .iter()
            .any(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        "replay of the send after the socket drop failed"
    );
    assert_eq!(peer.connections().len(), 1, "replay does not reconnect");
    session.finish().await
}

/// A peer that does not read holds back the send, so a guest write stays pending. The guest
/// cancels it: the native write stops without a partial effect, its `send-chunk` child records
/// no accepted bytes, and the cancel completes instead of waiting for the peer. The peer later
/// reads exactly the accepted bytes, and the send replays after a restart without reconnecting.
#[test]
#[timeout("3m")]
async fn p3_tcp_send_cancels_a_write_the_peer_holds_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let listener = tokio::net::TcpSocket::new_v4()?;
    listener.set_recv_buffer_size(4096)?;
    listener.bind("127.0.0.1:0".parse()?)?;
    let listener = listener.listen(1)?;
    let port = listener.local_addr()?.port();
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-send-held-back",
    )
    .await?;
    let connect =
        session.call::<Result<(), String>>("p3_tcp_connect", data_value!("a".to_string(), port));
    let ((mut peer, _), connected) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(listener.accept().await?) },
        connect
    )?;
    assert_eq!(connected, Ok(()));

    let sent: Result<(u64, String, Result<(), String>), String> = within(
        Duration::from_secs(60),
        "the cancelled write, which must not wait for the peer",
        session.call(
            "p3_tcp_send_until_held_back",
            data_value!("a".to_string(), 65536u32, 500u64),
        ),
    )
    .await??;
    let (accepted, ending, result) = sent.map_err(anyhow::Error::msg)?;
    assert_eq!(ending, "cancelled");
    assert_eq!(result, Ok(()));
    assert!(accepted > 0, "the peer's buffers take the first writes");

    let mut received = Vec::new();
    within(
        Duration::from_secs(30),
        "the read to end",
        peer.read_to_end(&mut received),
    )
    .await??;
    assert_eq!(
        received.len() as u64,
        accepted,
        "the peer gets exactly the accepted bytes"
    );

    let oplog = session
        .executor()
        .get_oplog(&session.worker_id, OplogIndex::INITIAL)
        .await?;
    // The accepted writes and the cancelled one are recorded, and each has an End.
    OplogRules::of(&oplog)
        .count("send-chunk Start", Count::at_least(2), |entry| {
            matches!(entry, PublicOplogEntry::Start(start)
                if start.function_name == "sockets::types::tcp-socket::send-chunk")
        })
        .calls(Calls::named("sockets::types::tcp-socket::send-chunk"))
        .each_has(Terminals::at_least(1).ends_only())
        .check();

    session.restart_executor().await?;
    let _: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert!(
        !session
            .oplog()
            .await?
            .iter()
            .any(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        "replay of the cancelled write failed"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err(),
        "replay does not reconnect"
    );
    session.finish().await
}

/// The guest drops a P3 TCP socket right after it opens the receive stream, before the receive
/// task runs. The stream owns the connection, so it still delivers the peer's bytes, and the
/// completed receive replays without the dropped socket.
#[test]
#[timeout("3m")]
async fn p3_tcp_receive_survives_dropping_the_socket(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"drop-7a3f", Reply::Silent).await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-receive-dropped-socket",
    )
    .await?;
    let received: Result<Vec<u8>, String> = session
        .call(
            "p3_tcp_receive_after_dropping_socket",
            data_value!(peer.port, 9u32),
        )
        .await?;
    assert_eq!(received, Ok(b"drop-7a3f".to_vec()));

    session.restart_executor().await?;
    let _: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert!(
        !session
            .oplog()
            .await?
            .iter()
            .any(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        "replay of the receive after the socket drop failed"
    );
    assert_eq!(peer.connections().len(), 1, "replay does not reconnect");
    session.finish().await
}

/// A revert cut inside an open send parent. The cut keeps the send `Start` and its first write,
/// and deletes the invocation of the second write. Recovery replays the retained write, the
/// next write after the cut is refused instead of being sent, and the send parent completes
/// with `connection-broken` under its original `Start`. The revert does not undo bytes that
/// already reached the peer, and Golem does not reconnect.
#[test]
#[timeout("3m")]
async fn p3_tcp_revert_inside_an_open_send_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = TcpPeer::start(b"", Reply::Silent).await?;
    let session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "p3-tcp-send-revert",
    )
    .await?;
    let _: Result<(), String> = session
        .call("p3_tcp_connect", data_value!("a".to_string(), peer.port))
        .await?;
    let opened: Result<(), String> = session
        .call("p3_tcp_open_send", data_value!("a".to_string()))
        .await?;
    assert_eq!(opened, Ok(()));
    for part in [b"one".to_vec(), b"two".to_vec()] {
        let written: Result<u32, String> = session
            .call("p3_tcp_write", data_value!("a".to_string(), part))
            .await?;
        assert_eq!(written, Ok(3));
    }
    peer.wait_until("both writes arrive", |connections| {
        connections.len() == 1 && connections[0].received == b"onetwo"
    })
    .await?;

    let oplog = session
        .executor()
        .get_oplog(&session.worker_id, OplogIndex::INITIAL)
        .await?;
    let start_of = |name: &str| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == name)
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let parent = start_of("sockets::types::tcp-socket::send");
    let chunks = start_of("sockets::types::tcp-socket::send-chunk");
    assert_eq!((parent.len(), chunks.len()), (1, 2));
    let parent = parent[0];
    // The last entry of the invocation that made the first write.
    let cut = oplog
        .iter()
        .find(|entry| {
            entry.oplog_index > chunks[0]
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        })
        .map(|entry| entry.oplog_index)
        .expect("the first write finishes");
    assert!(cut < chunks[1], "the cut deletes the second write");

    session
        .executor()
        .revert(
            &session.worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;

    let written: Result<u32, String> = session
        .call(
            "p3_tcp_write",
            data_value!("a".to_string(), b"three".to_vec()),
        )
        .await?;
    assert_eq!(
        written,
        Ok(0),
        "the live write after the cut is not accepted"
    );
    let closed: Result<(), String> = session
        .call("p3_tcp_close_send", data_value!("a".to_string()))
        .await?;
    assert_eq!(closed, Err("ErrorCode::ConnectionBroken".to_string()));
    peer.wait_until(
        "the connection from before the revert closes",
        |connections| connections.len() == 1 && connections[0].closed,
    )
    .await?;
    assert_eq!(peer.connections()[0].received, b"onetwo".to_vec());

    let oplog = session
        .executor()
        .get_oplog(&session.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
        "recovery after the cut failed: {oplog:?}"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == parent))
            .count(),
        1,
        "the send parent completes once under its original Start"
    );
    let revert = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
        .map(|entry| entry.oplog_index)
        .expect("the revert is recorded");
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| entry.oplog_index > revert
                && matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "sockets::types::tcp-socket::send-chunk"))
            .count(),
        1,
        "only the refused write records a chunk after the revert"
    );
    session.finish().await
}
