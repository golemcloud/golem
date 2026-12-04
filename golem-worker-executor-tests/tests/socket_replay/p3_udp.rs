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

//! Preview 3 UDP sockets across a crash and a replay.

use super::*;
use golem_test_framework::dsl::within;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// A completed P3 UDP exchange (bind, send, receive) is not repeated by replay: the peer gets no
/// second datagram, and the agent gets the datagram it received from the oplog.
#[test]
#[timeout("3m")]
async fn p3_udp_completed_exchange_replays_without_contacting_the_peer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "p3-udp-exchange").await?;

    let local = free_udp_address().await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), local.port()))
        .await?;
    assert_eq!(bound, Ok(()));
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"hello".to_vec()),
        )
        .await?;
    assert_eq!(sent, Ok(()));
    let (datagram, source) = peer.receive().await?;
    assert_eq!((datagram, source), (b"hello".to_vec(), local));

    let (receive, answer) = tokio::join!(
        session.call::<Result<(Vec<u8>, String), String>>(
            "p3_udp_receive",
            data_value!("u".to_string())
        ),
        // The socket is bound, so the datagram waits for the receive.
        peer.socket.send_to(b"world", local)
    );
    answer?;
    assert_eq!(
        receive?,
        Ok((b"world".to_vec(), format!("127.0.0.1:{}", peer.port())))
    );

    session.restart_executor().await?;
    let log: Vec<(String, Vec<u8>)> = session.call("received", data_value!()).await?;
    assert_eq!(log, vec![received("u", b"world")]);
    assert_eq!(
        peer.received_soon().await,
        Vec::<Vec<u8>>::new(),
        "replay sends no datagram"
    );
    assert_eq!(session.starts("sockets::types::udp-socket::send").await?, 1);
    assert_eq!(
        session
            .starts("sockets::types::udp-socket::receive")
            .await?,
        1
    );
    session.finish().await
}

/// A connected P3 UDP socket stays connected after replay, on the same local address, and its
/// send stores no bytes.
#[test]
#[timeout("3m")]
async fn p3_udp_connect_survives_replay_and_send_stores_no_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "udp-conn").await?;
    let local = free_udp_address().await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), local.port()))
        .await?;
    assert_eq!(bound, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), None::<u16>, b"udp-5c1e".to_vec()),
        )
        .await?;
    assert_eq!(sent, Ok(()));
    assert_eq!(peer.receive().await?, (b"udp-5c1e".to_vec(), local));

    session.restart_executor().await?;
    let local_after: Result<String, String> = session
        .call("p3_udp_local_address", data_value!("u".to_string()))
        .await?;
    let remote_after: Result<String, String> = session
        .call("p3_udp_remote_address", data_value!("u".to_string()))
        .await?;
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), None::<u16>, b"after".to_vec()),
        )
        .await?;
    assert_eq!(
        (local_after, remote_after, sent),
        (
            Ok(local.to_string()),
            Ok(format!("127.0.0.1:{}", peer.port())),
            Ok(())
        )
    );
    assert_eq!(peer.receive().await?, (b"after".to_vec(), local));
    assert!(!oplog_shows(&session, b"udp-5c1e").await?);
    assert!(!oplog_shows(&session, b"after").await?);
    session.finish().await
}

/// A bind to port 0 records the port the OS chose, so replay returns the same address and the
/// rebuilt socket sends from it.
#[test]
#[timeout("3m")]
async fn p3_udp_ephemeral_bind_keeps_its_port_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "udp-eph").await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), 0u16))
        .await?;
    assert_eq!(bound, Ok(()));
    let local: String = session
        .call::<Result<String, String>>("p3_udp_local_address", data_value!("u".to_string()))
        .await?
        .map_err(anyhow::Error::msg)?;
    assert!(!local.ends_with(":0"), "{local}");

    session.restart_executor().await?;
    let local_after: Result<String, String> = session
        .call("p3_udp_local_address", data_value!("u".to_string()))
        .await?;
    assert_eq!(local_after, Ok(local.clone()));
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"eph".to_vec()),
        )
        .await?;
    assert_eq!(sent, Ok(()));
    let (data, source) = peer.receive().await?;
    assert_eq!((data, source.to_string()), (b"eph".to_vec(), local));
    session.finish().await
}

/// A connect on an unbound socket binds it implicitly. The recorded address comes back after
/// replay, and the connected `send(None)` reaches the peer from it.
#[test]
#[timeout("3m")]
async fn p3_udp_implicit_bind_of_a_connect_survives_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "udp-impl").await?;
    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("u".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let local: String = session
        .call::<Result<String, String>>("p3_udp_local_address", data_value!("u".to_string()))
        .await?
        .map_err(anyhow::Error::msg)?;

    session.restart_executor().await?;
    let local_after: Result<String, String> = session
        .call("p3_udp_local_address", data_value!("u".to_string()))
        .await?;
    assert_eq!(local_after, Ok(local.clone()));
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), None::<u16>, b"impl".to_vec()),
        )
        .await?;
    assert_eq!(sent, Ok(()));
    let (data, source) = peer.receive().await?;
    assert_eq!((data, source.to_string()), (b"impl".to_vec(), local));
    session.finish().await
}

/// When the recorded local port is taken after the crash, the first live operation fails with
/// `connection-broken`, and so does every later one; the getters still answer from the entry.
#[test]
#[timeout("3m")]
async fn p3_udp_taken_port_after_replay_reports_connection_broken(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "udp-taken").await?;
    let local = free_udp_address().await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), local.port()))
        .await?;
    assert_eq!(bound, Ok(()));

    // The dropped executor releases the agent's native socket asynchronously; take the port as
    // soon as it is free.
    drop(session.executor.take());
    let _squatter = within(
        WAIT,
        format!("the old executor to release {local}"),
        async {
            loop {
                match UdpSocket::bind(local).await {
                    Ok(socket) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(50)).await
                    }
                    Err(error) => panic!("binding the recorded port failed: {error}"),
                }
            }
        },
    )
    .await?;
    // The executor is already dropped, and the squatter must bind before the next start, so
    // `restart_executor` does not fit here.
    session.executor = Some(start_with_overrides(deps, &context, sockets()).await?);
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"lost".to_vec()),
        )
        .await?;
    let sent_again: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"lost".to_vec()),
        )
        .await?;
    let local_after: Result<String, String> = session
        .call("p3_udp_local_address", data_value!("u".to_string()))
        .await?;
    assert_eq!(
        (sent, sent_again, local_after),
        (
            Err("ErrorCode::ConnectionBroken".to_string()),
            Err("ErrorCode::ConnectionBroken".to_string()),
            Ok(local.to_string())
        )
    );
    assert_eq!(peer.received_soon().await, Vec::<Vec<u8>>::new());

    // The loss is recorded: a second replay returns the same results without the squatter.
    drop(_squatter);
    session.restart_executor().await?;
    let sent_later: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"lost".to_vec()),
        )
        .await?;
    assert_eq!(sent_later, Err("ErrorCode::ConnectionBroken".to_string()));
    session.finish().await
}

/// `disconnect` is not recorded, but the entry follows it on replay: the rebuilt socket is bound
/// and not connected.
#[test]
#[timeout("3m")]
async fn p3_udp_disconnect_replays_from_the_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let other = UdpPeer::start().await?;
    let mut session = Session::start(deps, &context, host_api_tests, sockets(), "udp-disc").await?;
    let local = free_udp_address().await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), local.port()))
        .await?;
    assert_eq!(bound, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let disconnected: Result<(), String> = session
        .call("p3_udp_disconnect", data_value!("u".to_string()))
        .await?;
    assert_eq!(disconnected, Ok(()));

    session.restart_executor().await?;
    let remote: Result<String, String> = session
        .call("p3_udp_remote_address", data_value!("u".to_string()))
        .await?;
    let again: Result<(), String> = session
        .call("p3_udp_disconnect", data_value!("u".to_string()))
        .await?;
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(other.port()), b"free".to_vec()),
        )
        .await?;
    assert_eq!(
        (remote, again, sent),
        (
            Err("ErrorCode::InvalidState".to_string()),
            Err("ErrorCode::InvalidState".to_string()),
            Ok(())
        )
    );
    assert_eq!(other.receive().await?, (b"free".to_vec(), local));
    session.finish().await
}

async fn local_address(session: &Session, slot: &str) -> anyhow::Result<String> {
    session
        .call::<Result<String, String>>("p3_udp_local_address", data_value!(slot.to_string()))
        .await?
        .map_err(anyhow::Error::msg)
}

/// A disconnect after an implicit bind releases the native port, so the entry no longer
/// reports it. The next live send binds again on the unspecified address and records that
/// address, and the getter reports it, live and after replay. The socket address policy allows a
/// fixed port only on a loopback address, so the rebuild of that unconnected endpoint is refused
/// and the socket is lost.
#[test]
#[timeout("3m")]
async fn p3_udp_disconnect_after_an_implicit_bind_records_the_next_endpoint(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "udp-impl-disc").await?;
    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("u".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let disconnected: Result<(), String> = session
        .call("p3_udp_disconnect", data_value!("u".to_string()))
        .await?;
    assert_eq!(disconnected, Ok(()));
    assert_eq!(local_address(&session, "u").await?, "0.0.0.0:0");

    send_to(&session, "u", Some(peer.port()), b"live").await?;
    let (data, source) = peer.receive().await?;
    assert_eq!(data, b"live".to_vec());
    let local = local_address(&session, "u").await?;
    assert_eq!(local, format!("0.0.0.0:{}", source.port()));

    session.restart_executor().await?;
    assert_eq!(local_address(&session, "u").await?, local);
    let sent: Result<(), String> = session
        .call(
            "p3_udp_send",
            data_value!("u".to_string(), Some(peer.port()), b"replayed".to_vec()),
        )
        .await?;
    assert_eq!(sent, Err("ErrorCode::ConnectionBroken".to_string()));
    session.finish().await
}

/// A connect selects the interface address of a wildcard bind, also when a send bound the
/// socket implicitly. The entry records that address, and the rebuilt socket sends from it.
#[test]
#[timeout("3m")]
async fn p3_udp_connect_after_a_wildcard_bind_records_the_interface_address(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "udp-wildcard").await?;

    let bound: Result<(), String> = session
        .call("p3_udp_bind_any", data_value!("b".to_string(), 0u16))
        .await?;
    assert_eq!(bound, Ok(()));
    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("s".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    send_to(&session, "s", Some(peer.port()), b"first").await?;
    peer.receive().await?;

    let mut expected = Vec::new();
    for slot in ["b", "s"] {
        let wildcard = local_address(&session, slot).await?;
        let port = wildcard
            .strip_prefix("0.0.0.0:")
            .expect("wildcard address")
            .to_string();
        let connected: Result<(), String> = session
            .call("p3_udp_connect", data_value!(slot.to_string(), peer.port()))
            .await?;
        assert_eq!(connected, Ok(()));
        let local = local_address(&session, slot).await?;
        assert_eq!(local, format!("127.0.0.1:{port}"));
        expected.push(local);
    }

    session.restart_executor().await?;
    for (slot, local) in ["b", "s"].into_iter().zip(expected) {
        assert_eq!(local_address(&session, slot).await?, local);
        send_to(&session, slot, None, slot.as_bytes()).await?;
        let (data, source) = peer.receive().await?;
        assert_eq!(
            (data, source.to_string()),
            (slot.as_bytes().to_vec(), local)
        );
    }
    session.finish().await
}

/// On Linux a UDP connect that fails with `EINVAL` dissolves the old association before it tries
/// again, so the failed connect leaves the socket disconnected. The getter and a send to the
/// connected peer then fail, live and after reconstruction, and the rebuild does not connect the
/// socket to the old peer again.
#[test]
#[timeout("3m")]
async fn p3_udp_failed_connect_that_disconnects_replays_as_disconnected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let other = UdpPeer::start().await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "udp-failed-connect",
    )
    .await?;
    let local = free_udp_address().await?;
    let bound: Result<(), String> = session
        .call("p3_udp_bind", data_value!("u".to_string(), local.port()))
        .await?;
    assert_eq!(bound, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let failed: Result<(), String> = session
        .call(
            "p3_udp_connect_ipv4",
            data_value!("u".to_string(), "8.8.8.8:9".to_string()),
        )
        .await?;
    assert_eq!(failed, Err("ErrorCode::InvalidArgument".to_string()));

    let disconnected = (
        Err::<String, String>("ErrorCode::InvalidState".to_string()),
        Err::<(), String>("ErrorCode::InvalidArgument".to_string()),
    );
    let live = (
        session
            .call::<Result<String, String>>("p3_udp_remote_address", data_value!("u".to_string()))
            .await?,
        session
            .call::<Result<(), String>>(
                "p3_udp_send",
                data_value!("u".to_string(), None::<u16>, b"live".to_vec()),
            )
            .await?,
    );
    assert_eq!(live, disconnected);

    session.restart_executor().await?;
    let replayed = (
        session
            .call::<Result<String, String>>("p3_udp_remote_address", data_value!("u".to_string()))
            .await?,
        session
            .call::<Result<(), String>>(
                "p3_udp_send",
                data_value!("u".to_string(), None::<u16>, b"replayed".to_vec()),
            )
            .await?,
    );
    assert_eq!(replayed, disconnected);
    send_to(&session, "u", Some(other.port()), b"free").await?;
    assert_eq!(other.receive().await?, (b"free".to_vec(), local));
    session.finish().await
}

/// The endpoint rebuild binds the native socket on the recorded interface address and port, so
/// Linux keeps both on a later disconnect, unlike the implicit bind or the wildcard bind on port 0
/// that selected them. The entry records the rebuild and keeps them too: the getter reports the
/// address the peer sees after the disconnect, live and after a second reconstruction.
#[test]
#[timeout("3m")]
async fn p3_udp_disconnect_after_an_endpoint_rebuild_keeps_the_rebuilt_port(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let other = UdpPeer::start().await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "udp-rebuilt-disc",
    )
    .await?;

    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("i".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    let bound: Result<(), String> = session
        .call("p3_udp_bind_any", data_value!("w".to_string(), 0u16))
        .await?;
    assert_eq!(bound, Ok(()));
    let mut ports = Vec::new();
    for slot in ["i", "w"] {
        let connected: Result<(), String> = session
            .call("p3_udp_connect", data_value!(slot.to_string(), peer.port()))
            .await?;
        assert_eq!(connected, Ok(()));
        let local = local_address(&session, slot).await?;
        let port = local
            .strip_prefix("127.0.0.1:")
            .expect("interface address")
            .to_string();
        ports.push(port);
    }

    session.restart_executor().await?;
    for (slot, port) in ["i", "w"].into_iter().zip(&ports) {
        send_to(&session, slot, None, slot.as_bytes()).await?;
        let (_, source) = peer.receive().await?;
        assert_eq!(source.to_string(), format!("127.0.0.1:{port}"));
        let disconnected: Result<(), String> = session
            .call("p3_udp_disconnect", data_value!(slot.to_string()))
            .await?;
        assert_eq!(disconnected, Ok(()));
        assert_eq!(
            local_address(&session, slot).await?,
            format!("127.0.0.1:{port}")
        );
        send_to(&session, slot, Some(other.port()), b"live").await?;
        let (_, source) = other.receive().await?;
        assert_eq!(source.to_string(), format!("127.0.0.1:{port}"));
    }

    session.restart_executor().await?;
    for (slot, port) in ["i", "w"].into_iter().zip(&ports) {
        assert_eq!(
            local_address(&session, slot).await?,
            format!("127.0.0.1:{port}")
        );
        send_to(&session, slot, Some(other.port()), b"replayed").await?;
        let (_, source) = other.receive().await?;
        assert_eq!(source.to_string(), format!("127.0.0.1:{port}"));
    }
    session.finish().await
}

/// The rebuild that a live receive performs binds the recorded port, and Linux keeps that port on
/// a later disconnect. The guest drops the receive before it completes, so only the disconnect can
/// record the port: the getter and the source of the next datagram agree with the native socket,
/// live and after a second reconstruction.
#[test]
#[timeout("3m")]
async fn p3_udp_disconnect_after_an_abandoned_receive_keeps_the_rebuilt_port(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let other = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "udp-abandoned").await?;
    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("u".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let local = local_address(&session, "u").await?;
    assert!(local.starts_with("127.0.0.1:"), "{local}");

    session.restart_executor().await?;
    let abandoned: Result<bool, String> = session
        .call(
            "p3_udp_receive_abandoned",
            data_value!("u".to_string(), 200u64),
        )
        .await?;
    assert_eq!(abandoned, Ok(true));
    // The rebuild bound the recorded port before the guest dropped the receive.
    let taken = std::net::UdpSocket::bind(local.as_str());
    assert_eq!(
        taken.map(|_| ()).map_err(|error| error.kind()),
        Err(std::io::ErrorKind::AddrInUse)
    );
    let disconnected: Result<(), String> = session
        .call("p3_udp_disconnect", data_value!("u".to_string()))
        .await?;
    assert_eq!(disconnected, Ok(()));
    assert_eq!(local_address(&session, "u").await?, local);
    send_to(&session, "u", Some(other.port()), b"live").await?;
    assert_eq!(other.receive().await?.1.to_string(), local);

    session.restart_executor().await?;
    assert_eq!(local_address(&session, "u").await?, local);
    send_to(&session, "u", Some(other.port()), b"replayed").await?;
    assert_eq!(other.receive().await?.1.to_string(), local);
    session.finish().await
}

/// A disconnect after an implicit bind releases the port, and the socket stays bound without one:
/// a receive waits. The rebuild after a reconstruction restores that state instead of leaving an
/// unbound socket, whose receive fails with `invalid-state`.
#[test]
#[timeout("3m")]
async fn p3_udp_receive_after_a_released_disconnect_waits_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session =
        Session::start(deps, &context, host_api_tests, sockets(), "udp-released").await?;
    let created: Result<(), String> = session
        .call("p3_udp_create", data_value!("u".to_string()))
        .await?;
    assert_eq!(created, Ok(()));
    let connected: Result<(), String> = session
        .call("p3_udp_connect", data_value!("u".to_string(), peer.port()))
        .await?;
    assert_eq!(connected, Ok(()));
    let disconnected: Result<(), String> = session
        .call("p3_udp_disconnect", data_value!("u".to_string()))
        .await?;
    assert_eq!(disconnected, Ok(()));
    assert_eq!(local_address(&session, "u").await?, "0.0.0.0:0");
    let live: Result<bool, String> = session
        .call(
            "p3_udp_receive_abandoned",
            data_value!("u".to_string(), 200u64),
        )
        .await?;
    assert_eq!(live, Ok(true));

    session.restart_executor().await?;
    let replayed: Result<bool, String> = session
        .call(
            "p3_udp_receive_abandoned",
            data_value!("u".to_string(), 200u64),
        )
        .await?;
    assert_eq!(replayed, Ok(true));
    send_to(&session, "u", Some(peer.port()), b"after").await?;
    let (data, source) = peer.receive().await?;
    assert_eq!(data, b"after".to_vec());
    assert_eq!(
        local_address(&session, "u").await?,
        format!("0.0.0.0:{}", source.port())
    );
    session.finish().await
}

/// A disconnect releases the port of a socket bound on a loopback address with port 0 and keeps
/// the address. The endpoint rebuild restores both: after a reconstruction a receive waits, a
/// send leaves from the loopback address on a new port, and a connect to a remote address fails
/// from the loopback source as it does live.
#[test]
#[timeout("3m")]
async fn p3_udp_released_loopback_bind_keeps_its_address_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let peer = UdpPeer::start().await?;
    let mut session = Session::start(
        deps,
        &context,
        host_api_tests,
        sockets(),
        "udp-released-loopback",
    )
    .await?;
    for slot in ["live", "rebuilt"] {
        let bound: Result<(), String> = session
            .call("p3_udp_bind", data_value!(slot.to_string(), 0u16))
            .await?;
        assert_eq!(bound, Ok(()));
        let connected: Result<(), String> = session
            .call("p3_udp_connect", data_value!(slot.to_string(), peer.port()))
            .await?;
        assert_eq!(connected, Ok(()));
        let disconnected: Result<(), String> = session
            .call("p3_udp_disconnect", data_value!(slot.to_string()))
            .await?;
        assert_eq!(disconnected, Ok(()));
        assert_eq!(local_address(&session, slot).await?, "127.0.0.1:0");
    }
    let live = session
        .call::<Result<(), String>>(
            "p3_udp_connect_ipv4",
            data_value!("live".to_string(), "8.8.8.8:9".to_string()),
        )
        .await?;
    assert_eq!(live, Err("ErrorCode::InvalidArgument".to_string()));

    session.restart_executor().await?;
    let waits: Result<bool, String> = session
        .call(
            "p3_udp_receive_abandoned",
            data_value!("rebuilt".to_string(), 200u64),
        )
        .await?;
    assert_eq!(waits, Ok(true));
    assert_eq!(local_address(&session, "rebuilt").await?, "127.0.0.1:0");
    let replayed = session
        .call::<Result<(), String>>(
            "p3_udp_connect_ipv4",
            data_value!("rebuilt".to_string(), "8.8.8.8:9".to_string()),
        )
        .await?;
    assert_eq!(replayed, live);
    send_to(&session, "rebuilt", Some(peer.port()), b"after").await?;
    let (data, source) = peer.receive().await?;
    assert_eq!(data, b"after".to_vec());
    assert_eq!(source.ip().to_string(), "127.0.0.1");
    assert_eq!(
        local_address(&session, "rebuilt").await?,
        source.to_string()
    );
    session.finish().await
}
