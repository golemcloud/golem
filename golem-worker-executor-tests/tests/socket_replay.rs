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

//! Crash-and-replay baseline of agent sockets. An agent of the `SocketSession` type keeps P2 and
//! P3 sockets in named slots across invocations and talks to TCP and UDP peers in the test. The
//! peers count connections, bytes and datagrams, so each test checks what replay repeats, returns
//! from the oplog, or loses. Every test reconstructs the agent for real, with a simulated crash of a
//! running agent or with an executor restart over the same storage.
//!
//! These tests record the behaviour of the executor as it is. Where it is not yet the target of
//! the durable sockets plan, the test says so and names the ticket that changes it.

use crate::Tracing;
use golem_common::model::agent::{
    ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget, UpdateRecord,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{OplogIndex, OwnedAgentId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::within;
use golem_test_framework::dsl::{TestDsl, poll_until};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::inherit_test_dep;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Notify;
use tokio_util::task::AbortOnDropHandle;

#[cfg(target_os = "linux")]
mod platform {
    pub(super) fn assert_write_reset(error: &str) {
        assert_ne!(error, "closed", "Linux reports the reset");
    }

    pub(super) fn assert_read_reset(read: &Result<Vec<u8>, String>) {
        assert!(read.is_err(), "the read reports the reset: {read:?}");
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    pub(super) fn assert_write_reset(_error: &str) {}

    pub(super) fn assert_read_reset(_read: &Result<Vec<u8>, String>) {}
}

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const AGENT_TYPE: &str = "SocketSession";
const WAIT: Duration = Duration::from_secs(30);
/// How often the session checks the oplog and the metadata while it waits.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// One accepted connection of a [`TcpPeer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Connection {
    pub(crate) received: Vec<u8>,
    /// The lines that a [`Reply::Lines`] peer answered on this connection, in order.
    pub(crate) answered: Vec<String>,
    pub(crate) closed: bool,
}

impl Connection {
    /// The complete lines received on this connection.
    pub(crate) fn lines(&self) -> Vec<String> {
        let text = String::from_utf8_lossy(&self.received);
        // Every line before the last newline is complete, also an empty one.
        let complete = text.rfind('\n').map_or("", |end| &text[..=end]);
        complete
            .split_terminator('\n')
            .map(str::to_string)
            .collect()
    }
}

#[derive(Default)]
struct PeerLog {
    connections: Vec<Connection>,
    /// Whether a [`Reply::Lines`] peer held back its `held` line already.
    held_back: bool,
}

impl PeerLog {
    /// The answers of a [`Reply::Lines`] peer to the lines of connection `index` after the first
    /// `seen` ones. Updates `seen`.
    fn answer_lines(&mut self, index: usize, held: &str, seen: &mut usize) -> String {
        let lines = self.connections[index].lines();
        let mut answer = String::new();
        for line in &lines[*seen..] {
            if line == held && !self.held_back {
                self.held_back = true;
            } else {
                answer.push_str(&format!("ok {line}\n"));
                self.connections[index].answered.push(line.clone());
            }
        }
        *seen = lines.len();
        answer
    }
}

/// How a [`TcpPeer`] answers the lines it reads on a connection.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Reply {
    Silent,
    /// `"{text}\n"` to the first line, the same on every connection. Then the peer closes its
    /// write side.
    Fixed(&'static str),
    /// `"ok {line}\n"` to each line, on every connection, except the first copy of `held`,
    /// which the peer never answers. A client that sends `held` waits for its reply until the
    /// test crashes it.
    Lines {
        held: &'static str,
    },
}

/// A TCP peer on `127.0.0.1`. On each connection it first writes `greeting`, then answers the
/// lines it reads as `reply` says. It keeps every byte it reads per connection, and notes when
/// the agent closes a connection.
pub(crate) struct TcpPeer {
    pub(crate) port: u16,
    log: Arc<Mutex<PeerLog>>,
    changed: Arc<Notify>,
    _task: AbortOnDropHandle<()>,
}

impl TcpPeer {
    pub(crate) async fn start(greeting: &'static [u8], reply: Reply) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let log = Arc::new(Mutex::new(PeerLog::default()));
        let changed = Arc::new(Notify::new());
        let task = {
            let log = log.clone();
            let changed = changed.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let index = {
                        let mut log = log.lock().unwrap();
                        log.connections.push(Connection::default());
                        log.connections.len() - 1
                    };
                    changed.notify_waiters();
                    let log = log.clone();
                    let changed = changed.clone();
                    tokio::spawn(async move {
                        let _ = stream.write_all(greeting).await;
                        let mut replied = false;
                        let mut seen_lines = 0;
                        let mut buffer = [0u8; 1024];
                        loop {
                            match stream.read(&mut buffer).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let (has_line, lines_answer) = {
                                        let mut log = log.lock().unwrap();
                                        let received = &mut log.connections[index].received;
                                        received.extend_from_slice(&buffer[..n]);
                                        let has_line = received.contains(&b'\n');
                                        let lines_answer = match reply {
                                            Reply::Lines { held } => {
                                                log.answer_lines(index, held, &mut seen_lines)
                                            }
                                            Reply::Silent | Reply::Fixed(_) => String::new(),
                                        };
                                        (has_line, lines_answer)
                                    };
                                    changed.notify_waiters();
                                    if !lines_answer.is_empty() {
                                        let _ = stream.write_all(lines_answer.as_bytes()).await;
                                    }
                                    if let Reply::Fixed(text) = reply
                                        && has_line
                                        && !replied
                                    {
                                        replied = true;
                                        let _ =
                                            stream.write_all(format!("{text}\n").as_bytes()).await;
                                        let _ = stream.shutdown().await;
                                    }
                                }
                            }
                        }
                        log.lock().unwrap().connections[index].closed = true;
                        changed.notify_waiters();
                    });
                }
            })
        };
        Ok(Self {
            port,
            log,
            changed,
            _task: AbortOnDropHandle::new(task),
        })
    }

    pub(crate) fn connections(&self) -> Vec<Connection> {
        self.log.lock().unwrap().connections.clone()
    }

    /// Waits until `condition` holds for the connections of the peer.
    pub(crate) async fn wait_until(
        &self,
        what: &str,
        condition: impl Fn(&[Connection]) -> bool,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.changed.notified();
                if condition(&self.log.lock().unwrap().connections) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("{what}: peer connections {:?}", self.connections()))
    }
}

/// A UDP peer on `127.0.0.1`.
struct UdpPeer {
    socket: UdpSocket,
}

impl UdpPeer {
    async fn start() -> anyhow::Result<Self> {
        Ok(Self {
            socket: UdpSocket::bind("127.0.0.1:0").await?,
        })
    }

    fn port(&self) -> u16 {
        self.socket.local_addr().unwrap().port()
    }

    async fn receive(&self) -> anyhow::Result<(Vec<u8>, SocketAddr)> {
        let mut buffer = [0u8; 1024];
        let (len, source) = within(
            WAIT,
            "a datagram at the UDP peer",
            self.socket.recv_from(&mut buffer),
        )
        .await??;
        Ok((buffer[..len].to_vec(), source))
    }

    /// The datagrams that arrive within a short time. Used to show that none arrives.
    async fn received_soon(&self) -> Vec<Vec<u8>> {
        let mut datagrams = Vec::new();
        let mut buffer = [0u8; 1024];
        while let Ok(Ok((len, _))) = tokio::time::timeout(
            Duration::from_millis(500),
            self.socket.recv_from(&mut buffer),
        )
        .await
        {
            datagrams.push(buffer[..len].to_vec());
        }
        datagrams
    }
}

struct Session {
    executor: Option<TestWorkerExecutor>,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

fn sockets() -> TestExecutorOverrides {
    TestExecutorOverrides::agent_sockets_enabled()
}

/// Sockets on, and a snapshot after every invocation.
fn sockets_and_snapshots() -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        ..TestExecutorOverrides::default()
    }
    .with_agent_sockets()
}

impl Session {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        name: &str,
    ) -> anyhow::Result<Self> {
        let executor = start_with_overrides(deps, context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let agent_id = agent_key!(AGENT_TYPE, name);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        Ok(Self {
            executor: Some(executor),
            component,
            agent_id,
            worker_id,
        })
    }

    fn executor(&self) -> &TestWorkerExecutor {
        self.executor.as_ref().expect("executor is running")
    }

    async fn call<T: FromSchema>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor()
            .invoke_and_await_agent(&self.component, &self.agent_id, method, params)
            .await?
            .into_typed::<T>()
    }

    /// Drops the executor and starts a new one over the same storage, so the next invocation
    /// rebuilds the agent from its oplog. A simulated crash would not do for an idle agent: it
    /// restarts only a running one.
    async fn restart_executor(&mut self) -> anyhow::Result<()> {
        let executor = self.executor.take().expect("executor is running");
        self.executor = Some(executor.restart(Teardown::Drop).await?);
        Ok(())
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntry>> {
        Ok(self
            .executor()
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .map(|entry| entry.entry)
            .collect())
    }

    async fn public_oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor()
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await
    }

    async fn starts(&self, function_name: &str) -> anyhow::Result<usize> {
        Ok(self.public_oplog().await?.starts_of(function_name).len())
    }

    async fn snapshots(&self) -> anyhow::Result<usize> {
        Ok(self.public_oplog().await?.snapshot_indexes().len())
    }

    /// Waits until the oplog holds more than `count` snapshots. The invocation loop takes the
    /// snapshot after it returned the result of the invocation.
    async fn wait_for_snapshot_after(&self, count: usize) -> anyhow::Result<usize> {
        poll_until(
            WAIT,
            POLL_INTERVAL,
            format!("a snapshot after {count}"),
            || async {
                let snapshots = self.snapshots().await?;
                Ok(if snapshots > count {
                    Ok(snapshots)
                } else {
                    Err(format!("{snapshots} snapshots"))
                })
            },
        )
        .await
    }

    /// Waits until the oplog holds a snapshot after the start of the latest invocation of
    /// `method`, and gives the number of snapshots. A snapshot of an earlier invocation, such as
    /// the initialization, does not count.
    async fn wait_for_snapshot_after_call(&self, method: &str) -> anyhow::Result<usize> {
        poll_until(
            WAIT,
            POLL_INTERVAL,
            format!("a snapshot after the latest call of {method}"),
            || async {
                let oplog = self.public_oplog().await?;
                let start = oplog
                    .method_starts(method)
                    .last()
                    .map(|start| start.oplog_index);
                let snapshots = oplog.snapshot_indexes();
                Ok(match start {
                    Some(start) if snapshots.iter().any(|snapshot| *snapshot > start) => {
                        Ok(snapshots.len())
                    }
                    _ => Err(format!("{} snapshots", snapshots.len())),
                })
            },
        )
        .await
    }

    /// Waits for the outcome of the latest update attempt: `Ok` with nothing for a successful
    /// update, `Err` with the details of a failed one.
    async fn update_outcome(&self, attempts_before: usize) -> anyhow::Result<Result<(), String>> {
        poll_until(
            WAIT,
            POLL_INTERVAL,
            "the outcome of the update attempt",
            || async {
                let metadata = self.executor().get_worker_metadata(&self.worker_id).await?;
                let outcomes = metadata
                    .updates
                    .iter()
                    .filter_map(|update| match update {
                        UpdateRecord::SuccessfulUpdate(_) => Some(Ok(())),
                        UpdateRecord::FailedUpdate(update) => {
                            Some(Err(update.details.clone().unwrap_or_default()))
                        }
                        UpdateRecord::PendingUpdate(_) => None,
                    })
                    .collect::<Vec<_>>();
                Ok(outcomes
                    .get(attempts_before)
                    .cloned()
                    .ok_or_else(|| format!("{} outcomes", outcomes.len())))
            },
        )
        .await
    }

    async fn finish(self) -> anyhow::Result<()> {
        self.executor()
            .check_oplog_is_queryable(&self.worker_id)
            .await
    }
}

/// A `127.0.0.1` UDP address that was free a moment ago.
async fn free_udp_address() -> anyhow::Result<SocketAddr> {
    Ok(UdpSocket::bind("127.0.0.1:0").await?.local_addr()?)
}

fn received(slot: &str, data: &[u8]) -> (String, Vec<u8>) {
    (slot.to_string(), data.to_vec())
}

/// Whether the public oplog shows `bytes`, as text or as a byte list.
async fn oplog_shows(session: &Session, bytes: &[u8]) -> anyhow::Result<bool> {
    let rendered = format!("{:?}", session.oplog().await?);
    Ok(rendered.contains(std::str::from_utf8(bytes)?) || rendered.contains(&format!("{bytes:?}")))
}

async fn send_to(
    session: &Session,
    slot: &str,
    port: Option<u16>,
    data: &[u8],
) -> anyhow::Result<()> {
    session
        .call::<Result<(), String>>(
            "p3_udp_send",
            data_value!(slot.to_string(), port, data.to_vec()),
        )
        .await?
        .map_err(anyhow::Error::msg)
}

pub(crate) mod driver_reconnect;
mod p2_tcp;
mod p2_udp;
mod p3_tcp;
mod p3_udp;
