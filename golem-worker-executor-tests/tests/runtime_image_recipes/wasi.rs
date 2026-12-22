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

/// A TCP peer on `127.0.0.1` whose connections the test accepts and keeps open. The listener does
/// not block, so a connection that a connect completed is in its queue when the test looks.
pub(crate) struct TcpPeer {
    pub(crate) port: u16,
    listener: std::net::TcpListener,
    accepted: Vec<std::net::TcpStream>,
}

impl TcpPeer {
    pub(crate) fn start() -> anyhow::Result<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            port: listener.local_addr()?.port(),
            listener,
            accepted: Vec::new(),
        })
    }

    /// Accepts the next connection and keeps it open. Fails when no connection comes in time.
    pub(crate) async fn accept(&mut self) -> anyhow::Result<()> {
        let stream = within(PROBE_TIMEOUT, "a connection to the TCP peer", async {
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => return Ok::<_, std::io::Error>(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await??;
        self.accepted.push(stream);
        Ok(())
    }

    /// Whether a connection that the test did not accept is in the queue. A queued connection is
    /// accepted and kept open.
    pub(crate) fn has_queued_connection(&mut self) -> anyhow::Result<bool> {
        match self.listener.accept() {
            Ok((stream, _)) => {
                self.accepted.push(stream);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

/// A TCP peer on `127.0.0.1` that resets each connection after it reads one byte from it.
struct ResettingPeer {
    port: u16,
    _task: AbortOnDropHandle<()>,
}

impl ResettingPeer {
    async fn start() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read_exact(&mut [0u8]).await;
                let _ = stream.set_zero_linger();
            }
        });
        Ok(Self {
            port,
            _task: AbortOnDropHandle::new(task),
        })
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

/// The payload of a `wasi:filesystem/descriptor` record. It has the shape of the executor's
/// descriptor record, so it decodes and encodes the same bytes.
#[derive(Clone, Debug, PartialEq, Eq, desert_rust::BinaryCodec)]
enum DescriptorPayload {
    Preopen {
        path: String,
        access: u8,
    },
    Opened {
        path: String,
        directory: bool,
        access: u8,
    },
}

const READ: u8 = 1;
const READ_WRITE: u8 = 4;

/// The preopen record of `live` with its payload changed by `alter`.
fn altered_preopen(
    live: &[HostResourceRecord],
    alter: fn(String, u8) -> DescriptorPayload,
) -> Vec<HostResourceRecord> {
    live.iter()
        .filter(|record| record.recipe == "wasi:filesystem/descriptor")
        .filter_map(
            |record| match desert_rust::deserialize::<DescriptorPayload>(&record.payload) {
                Ok(DescriptorPayload::Preopen { path, access }) => Some(HostResourceRecord {
                    payload: desert_rust::serialize_to_byte_vec(&alter(path, access))
                        .expect("the payload encodes"),
                    ..record.clone()
                }),
                _ => None,
            },
        )
        .collect()
}

/// A preopen record recreates only into the preopen at the same guest path with the same access.
/// The preopen of an agent is always the root at the empty path with read and write access, so
/// the altered records stand for a restart whose preopen differs: each is a miss. The unaltered
/// record alone recreates, so the miss comes from the alteration.
#[test]
#[timeout("4m")]
async fn a_preopen_at_another_path_or_with_another_access_is_a_miss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "preopen").await?;
    let held: Result<(), String> = holder
        .call(
            "hold_files",
            data_value!("held".to_string(), "0123456789".to_string(), 3u64),
        )
        .await?;
    assert_eq!(held, Ok(()));

    let observed = holder
        .observe_altered(|live| {
            vec![
                altered_preopen(live, |path, access| DescriptorPayload::Preopen {
                    path,
                    access,
                }),
                altered_preopen(live, |_, access| DescriptorPayload::Preopen {
                    path: "/other".to_string(),
                    access,
                }),
                altered_preopen(live, |path, _| DescriptorPayload::Preopen {
                    path,
                    access: READ,
                }),
            ]
        })
        .await?;

    let preopens = observed
        .live_of("wasi:filesystem/descriptor")
        .into_iter()
        .filter_map(|record| desert_rust::deserialize::<DescriptorPayload>(&record.payload).ok())
        .filter(|payload| matches!(payload, DescriptorPayload::Preopen { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        preopens,
        vec![DescriptorPayload::Preopen {
            path: String::new(),
            access: READ_WRITE,
        }],
        "the agent holds one preopen, the root with read and write access"
    );
    let [unaltered, other_path, other_access] = observed.altered.as_slice() else {
        panic!("three altered sets were recreated: {:?}", observed.altered);
    };
    assert_eq!(unaltered, &Ok(()), "the unaltered preopen recreates");
    for (outcome, what, reason) in [
        (other_path, "another path", "not at /other"),
        (other_access, "another access", "not the recorded one"),
    ] {
        let error = outcome
            .as_ref()
            .expect_err("a preopen with a changed identity is a miss");
        assert!(
            error.contains("recreation missed") && error.contains(reason),
            "the preopen with {what} is a miss for that reason: {error}"
        );
    }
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
    let mut tcp_peer = TcpPeer::start()?;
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
    tcp_peer.accept().await?;

    let observed = holder.observe().await?;

    assert!(
        !tcp_peer.has_queued_connection()?,
        "neither replay nor the recreation connects to the peer"
    );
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
    let resetting_peer = ResettingPeer::start().await?;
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
