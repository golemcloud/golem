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

//! The recipes of the WASI resources.

use super::*;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio_util::task::AbortOnDropHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// A TCP peer on `127.0.0.1` that accepts connections and keeps them open, or resets each after
/// it reads one byte from it. It counts the connections it accepted.
pub(crate) struct TcpPeer {
    pub(crate) port: u16,
    accepted: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<()>,
}

impl TcpPeer {
    pub(crate) async fn start(reset: bool) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        let task = tokio::spawn(async move {
            let mut accepted = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                if reset {
                    let _ = stream.read_exact(&mut [0u8]).await;
                    let _ = stream.set_zero_linger();
                } else {
                    accepted.push(stream);
                }
            }
        });
        Ok(Self {
            port,
            accepted: count,
            _task: AbortOnDropHandle::new(task),
        })
    }

    /// How many connections the peer accepted.
    pub(crate) fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// A preopen, a directory, a file, streams of the file from an offset and a directory listing
/// that gave one of its entries come back as replay makes them: the file stream at its offset and
/// the listing with only its unread entry.
#[test]
#[timeout("4m")]
async fn files_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "files").await?;
    let held: Result<(), String> = holder
        .call(
            "hold_files",
            data_value!("held".to_string(), "0123456789".to_string(), 3u64),
        )
        .await?;
    assert_eq!(held, Ok(()));

    let observed = holder.observe().await?;

    assert_eq!(
        observed.live_of("wasi:filesystem/descriptor").len(),
        3,
        "the preopen, the directory and the file are recorded"
    );
    for recipe in [
        "wasi:filesystem@0.2/directory-entry-stream",
        "wasi:io@0.2/input-stream",
        "wasi:io@0.2/output-stream",
        "wasi:io@0.2/pollable",
    ] {
        assert_eq!(
            observed.live_of(recipe).len(),
            1,
            "one {recipe} is recorded"
        );
    }
    observed.assert_recreated_as_replayed();
    Ok(())
}

/// A connected P2 TCP socket with options set before the connect, its streams and their
/// pollables, a streamed P2 UDP socket with a hop limit and its datagram streams with a send
/// permit, and a lookup that gave its first address come back as replay makes them. The
/// connection is lost after replay, so a recipe that copies the live socket differs, and the
/// getters of the options read the native sockets, so a recipe that does not set them differs.
#[test]
#[timeout("4m")]
async fn sockets_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let tcp_peer = TcpPeer::start(false).await?;
    let udp_peer = UdpSocket::bind("127.0.0.1:0").await?;
    let holder = Holder::start(deps, &context, host_api_tests, "sockets").await?;
    for (method, params) in [
        ("hold_tcp", data_value!(tcp_peer.port)),
        ("hold_udp", data_value!(udp_peer.local_addr()?.port())),
        ("hold_lookup", data_value!("localhost".to_string())),
    ] {
        let held: Result<(), String> = holder.call(method, params).await?;
        assert_eq!(held, Ok(()), "{method}");
    }

    let observed = holder.observe().await?;

    for (recipe, count) in [
        ("wasi:sockets@0.2/tcp-socket", 1),
        ("wasi:sockets@0.2/udp-socket", 1),
        ("wasi:sockets@0.2/incoming-datagram-stream", 1),
        ("wasi:sockets@0.2/outgoing-datagram-stream", 1),
        ("wasi:sockets@0.2/resolve-address-stream", 1),
        ("wasi:io@0.2/input-stream", 1),
        ("wasi:io@0.2/output-stream", 1),
        ("wasi:io@0.2/pollable", 6),
    ] {
        assert_eq!(observed.live_of(recipe).len(), count, "{recipe} records");
    }
    assert_eq!(
        observed.replayed_view_of("wasi:sockets@0.2/tcp-socket")[2],
        "Ok(true)",
        "keep-alive is enabled on the replayed socket"
    );
    assert_eq!(
        observed.replayed_view_of("wasi:sockets@0.2/udp-socket")[2],
        "Ok(9)",
        "the hop limit is set on the replayed socket"
    );
    let live_tcp = observed.live_of("wasi:sockets@0.2/tcp-socket")[0];
    assert_ne!(
        Some(&live_tcp.payload),
        observed
            .replayed_at(live_tcp.rep)
            .map(|record| &record.payload),
        "replay loses the connection of the live socket"
    );
    observed.assert_recreated_as_replayed();
    Ok(())
}

/// The error of a read from a connection that its peer reset comes back as the error that replay
/// rebuilds from the recorded failure. Off Linux the read can end the stream instead, and the
/// agent then keeps no error.
#[test]
#[timeout("4m")]
async fn a_stream_error_is_recreated_as_replay_reconstructs_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let resetting_peer = TcpPeer::start(true).await?;
    let holder = Holder::start(deps, &context, host_api_tests, "stream-error").await?;
    let held: Result<bool, String> = holder
        .call("hold_reset_error", data_value!(resetting_peer.port))
        .await?;
    let held = held.map_err(anyhow::Error::msg)?;
    if cfg!(target_os = "linux") {
        assert!(held, "Linux reports the reset to the read");
    }

    let observed = holder.observe().await?;

    assert_eq!(
        observed.live_of("wasi:io@0.2/error").len(),
        usize::from(held),
        "the error is recorded when the agent keeps it"
    );
    observed.assert_recreated_as_replayed();
    Ok(())
}

/// A clock pollable, stdin, stdout, stderr, the network, the terminals when the agent has any,
/// and the P3 preopen, a P3 descriptor and bound P3 sockets come back as replay makes them.
#[test]
#[timeout("4m")]
async fn clocks_stdio_and_p3_resources_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "stdio").await?;
    for (method, params) in [
        ("hold_timer", data_value!(600_000u64)),
        ("hold_stdio", data_value!()),
        ("hold_p3", data_value!("p3.txt".to_string())),
    ] {
        let held: Result<(), String> = holder.call(method, params).await?;
        assert_eq!(held, Ok(()), "{method}");
    }

    let observed = holder.observe().await?;

    for (recipe, count) in [
        ("wasi:io@0.2/pollable", 1),
        ("wasi:io@0.2/input-stream", 1),
        ("wasi:io@0.2/output-stream", 2),
        ("wasi:sockets@0.2/network", 1),
        ("wasi:filesystem/descriptor", 2),
        ("wasi:sockets@0.3/tcp-socket", 1),
        ("wasi:sockets@0.3/udp-socket", 1),
    ] {
        assert_eq!(observed.live_of(recipe).len(), count, "{recipe} records");
    }
    observed.assert_recreated_as_replayed();
    Ok(())
}
