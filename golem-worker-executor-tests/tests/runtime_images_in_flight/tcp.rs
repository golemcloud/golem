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

//! Runtime images of invocations that hold a stream of a TCP socket. The connection does not survive
//! a crash, so the guest gets what the oplog has and then the loss, as in a full replay. Each test
//! counts the connections and the bytes at the peer.

use super::{
    IMAGE_TIMEOUT, InFlightFixture, first_recovery, frequent_images_without_suspension,
    heap_checksum, images_in_flight, is_timer, open_entries, postponed_after, start_fixture,
};
use crate::Tracing;
use crate::image_decline_logs;
use golem_common::data_value;
use golem_common::model::OplogIndex;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_test_framework::dsl::{TestDsl, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio_util::task::AbortOnDropHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const RECEIVE: &str = "sockets::types::tcp-socket::receive";
const SEND: &str = "sockets::types::tcp-socket::send";
const RECEIVE_CHUNK: &str = "sockets::types::tcp-socket::receive-chunk";
const SEND_CHUNK: &str = "sockets::types::tcp-socket::send-chunk";

/// What the guest method `send_tcp` writes before its timer.
const FIRST_WRITE: &[u8] = b"first";

/// More bytes than the buffers of a connection take while the peer does not read.
const LARGE_WRITE: u32 = 15_000_000;

/// The most bytes that one recorded write carries.
const WRITE_CHUNK: usize = 64 * 1024;

/// As [`frequent_images_without_suspension`], for an agent with sockets: a suspension would lose the
/// connection before the crash does.
fn frequent_images(config: &mut GolemConfig) {
    frequent_images_without_suspension(config);
    config.agent_sockets.enabled = true;
}

/// The period of [`an_image_every_four_seconds`], in which the guest gets a chunk after an image.
const LONG_PERIOD: Duration = Duration::from_secs(4);

/// As [`frequent_images`], with one image in each [`LONG_PERIOD`].
fn an_image_every_four_seconds(config: &mut GolemConfig) {
    frequent_images(config);
    config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
        period: LONG_PERIOD,
    };
}

/// One accepted connection of a [`BytePeer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Connection {
    received: Vec<u8>,
    closed: bool,
}

/// A TCP server that keeps the bytes of each connection. The test writes to the connections itself.
struct BytePeer {
    port: u16,
    connections: watch::Receiver<Vec<Connection>>,
    writers: mpsc::UnboundedReceiver<OwnedWriteHalf>,
    reads: watch::Sender<bool>,
    _task: AbortOnDropHandle<()>,
}

impl BytePeer {
    async fn start() -> anyhow::Result<Self> {
        let peer = Self::start_without_reading().await?;
        peer.read();
        Ok(peer)
    }

    /// The peer reads nothing before [`Self::read`].
    async fn start_without_reading() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (log, connections) = watch::channel(Vec::<Connection>::new());
        let (opened, writers) = mpsc::unbounded_channel();
        let (reads, may_read) = watch::channel(false);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (mut reader, writer) = stream.into_split();
                let position = log.borrow().len();
                log.send_modify(|log| log.push(Connection::default()));
                let _ = opened.send(writer);
                let log = log.clone();
                let mut may_read = may_read.clone();
                tokio::spawn(async move {
                    let _ = may_read.wait_for(|may_read| *may_read).await;
                    let mut buffer = vec![0; 1 << 16];
                    while let Ok(count @ 1..) = reader.read(&mut buffer).await {
                        log.send_modify(|log| {
                            log[position].received.extend_from_slice(&buffer[..count])
                        });
                    }
                    log.send_modify(|log| log[position].closed = true);
                });
            }
        });
        Ok(Self {
            port,
            connections,
            writers,
            reads,
            _task: AbortOnDropHandle::new(task),
        })
    }

    fn read(&self) {
        self.reads.send_replace(true);
    }

    /// The write side of the next connection. The connection closes for the agent when it is dropped.
    async fn connection(&mut self) -> anyhow::Result<OwnedWriteHalf> {
        within(IMAGE_TIMEOUT, "a connection", self.writers.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("the peer stopped"))
    }

    /// Waits until the agent closed its connection, and gives what the only one received.
    async fn received(&mut self) -> anyhow::Result<Vec<u8>> {
        let connections = within(
            IMAGE_TIMEOUT,
            "the end of the connection",
            self.connections
                .wait_for(|log| log.iter().all(|connection| connection.closed)),
        )
        .await??
        .clone();
        assert_eq!(connections.len(), 1, "the agent connected once");
        Ok(connections.into_iter().next().unwrap().received)
    }
}

impl InFlightFixture {
    /// Waits for `count` timers of the guest, and gives the `Start` of the last one.
    async fn timer(&self, count: usize) -> anyhow::Result<OplogIndex> {
        let oplog = self
            .recorded("the timer", |oplog| {
                oplog.iter().filter(|entry| is_timer(entry)).count() == count
            })
            .await?;
        Ok(oplog
            .iter()
            .rfind(|entry| is_timer(entry))
            .expect("the timer")
            .oplog_index)
    }

    /// Crashes the agent after `image`, and gives the result of `run` when the start after the crash
    /// used that image or a later one.
    async fn crash_after(
        &self,
        image: OplogIndex,
        run: tokio::task::JoinHandle<anyhow::Result<golem_test_framework::dsl::AgentResult>>,
    ) -> anyhow::Result<(OplogIndex, String)> {
        let mut events = self.executor.capture_output(&self.worker_id).await?;
        self.executor.simulated_crash(&self.worker_id).await?;
        let result = run.await??.into_typed::<String>()?;
        let restored = first_recovery(&mut events).await?;
        assert!(restored >= image, "the start used an image of the wait");
        Ok((restored, result))
    }
}

/// How many chunks of `function` have their result.
fn ended_chunks(oplog: &[PublicOplogEntryWithIndex], function: &str) -> usize {
    oplog
        .starts_of(function)
        .iter()
        .filter(|start| !oplog.call(start.oplog_index).ends.is_empty())
        .count()
}

/// The write that waits when the image at `image` is taken: the image names it, and it has no result
/// before the image.
fn waiting_write(
    oplog: &[PublicOplogEntryWithIndex],
    image: OplogIndex,
) -> Option<&PublicOplogEntryWithIndex> {
    let entry = oplog.iter().find(|entry| entry.oplog_index == image)?;
    let calls = &open_entries(entry)?.calls;
    oplog.starts_of(SEND_CHUNK).into_iter().find(|write| {
        calls.contains(&write.oplog_index)
            && oplog
                .call(write.oplog_index)
                .ends
                .iter()
                .all(|end| end.oplog_index > image)
    })
}

impl InFlightFixture {
    /// Waits for an image in which the last write of the guest waits.
    async fn image_of_a_waiting_write(&self) -> anyhow::Result<OplogIndex> {
        let find = |oplog: &[PublicOplogEntryWithIndex]| {
            let last = oplog.starts_of(SEND_CHUNK).last()?.oplog_index;
            oplog
                .iter()
                .filter(|_| oplog.call(last).ends.is_empty())
                .map(|entry| entry.oplog_index)
                .find(|image| {
                    waiting_write(oplog, *image).is_some_and(|write| write.oplog_index == last)
                })
        };
        let oplog = self
            .recorded("an image of a write that waits", |oplog| {
                find(oplog).is_some()
            })
            .await?;
        Ok(find(&oplog).expect("the awaited image"))
    }
}

/// Checks that the peer got the `accepted` bytes. The connection may have taken the bytes of one more
/// write before the crash, whose result was then not recorded.
fn assert_sent_once(received: usize, accepted: usize) {
    assert!(
        (accepted..=accepted + WRITE_CHUNK).contains(&received),
        "the peer got {received} bytes, and the guest knows of {accepted}"
    );
}

/// The guest waits for bytes that do not come. The stream then ends, and its result is the loss.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_waiting_tcp_receive_gets_the_loss_after_a_start_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start().await?;
    let run = fixture.spawn("receive_tcp", data_value!(peer.port, 16u32, 500u64));
    let mut connection = peer.connection().await?;
    connection.write_all(b"hello").await?;
    let timer = fixture.timer(1).await?;
    let image = fixture.image_in_call_after(timer, "receive-chunk").await?;

    let (_, result) = fixture.crash_after(image, run).await?;
    let expected = format!("{} \"hello\" \"\" connection-broken", heap_checksum(1));
    assert_eq!(result, expected);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;
    assert_eq!(peer.received().await?, b"");
    Ok(())
}

/// The guest read the first bytes of a chunk. The image has the other ones.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_rest_of_a_tcp_chunk_comes_from_the_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start().await?;
    let run = fixture.spawn("receive_tcp", data_value!(peer.port, 2u32, 2000u64));
    let mut connection = peer.connection().await?;
    connection.write_all(b"hello").await?;
    let timer = fixture.timer(1).await?;
    let image = fixture
        .image_in_call_after(timer, "monotonic-clock")
        .await?;

    let (_, result) = fixture.crash_after(image, run).await?;
    let expected = format!("{} \"he\" \"llo\" connection-broken", heap_checksum(1));
    assert_eq!(result, expected);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;
    assert_eq!(peer.received().await?, b"");
    Ok(())
}

/// A chunk that came after the image is in the oplog, and the guest gets it before the loss.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn tcp_chunks_after_the_image_come_from_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        an_image_every_four_seconds,
    )
    .await?;
    let mut peer = BytePeer::start().await?;
    let nap = LONG_PERIOD + Duration::from_secs(1);
    let run = fixture.spawn(
        "receive_tcp",
        data_value!(peer.port, 16u32, nap.as_millis() as u64),
    );
    let mut connection = peer.connection().await?;
    connection.write_all(b"hello").await?;
    let timer = fixture.timer(1).await?;
    let image = fixture
        .image_in_call_after(timer, "monotonic-clock")
        .await?;
    connection.write_all(b" world").await?;
    fixture
        .recorded("the chunk after the image", |oplog| {
            ended_chunks(oplog, RECEIVE_CHUNK) == 2
        })
        .await?;

    let (restored, result) = fixture.crash_after(image, run).await?;
    let oplog = fixture.oplog().await?;
    assert!(
        restored < oplog.starts_of(RECEIVE_CHUNK)[1].oplog_index,
        "the start used an image from before the chunk"
    );
    let expected = format!(
        "{} \"hello\" \" world\" connection-broken",
        heap_checksum(1)
    );
    assert_eq!(result, expected);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;
    assert_eq!(peer.received().await?, b"");
    Ok(())
}

/// The peer closed the connection and the guest read to the end before the image, but not the result
/// of the stream. That result is recorded, so the crash does not change it to the loss.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_result_of_a_tcp_receive_that_ended_before_the_image_is_the_recorded_one(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start().await?;
    let run = fixture.spawn("receive_tcp", data_value!(peer.port, 16u32, 2000u64));
    let mut connection = peer.connection().await?;
    connection.write_all(b"hello").await?;
    drop(connection);
    let timer_after_the_end = fixture.timer(2).await?;
    let image = fixture
        .image_in_call_after(timer_after_the_end, "monotonic-clock")
        .await?;

    let (_, result) = fixture.crash_after(image, run).await?;
    let expected = format!("{} \"hello\" \"\" closed", heap_checksum(1));
    assert_eq!(result, expected);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;
    assert_eq!(peer.received().await?, b"");
    Ok(())
}

/// The peer gets the bytes from before the crash, and none of the later ones.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_open_tcp_send_gets_the_loss_after_a_start_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start().await?;
    let run = fixture.spawn("send_tcp", data_value!(peer.port, 2000u64, 3u32));
    let timer = fixture.timer(1).await?;
    let image = fixture
        .image_in_call_after(timer, "monotonic-clock")
        .await?;

    let (_, result) = fixture.crash_after(image, run).await?;
    let expected = format!("{} 0 connection-broken", heap_checksum(1));
    assert_eq!(result, expected);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&expected))
        .await?;
    assert_eq!(peer.received().await?, FIRST_WRITE);
    Ok(())
}

/// The peer does not read, so a write of the guest waits. The start from the image of that wait does
/// not write it again.
#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn a_waiting_tcp_write_is_not_sent_again_after_a_start_from_an_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start_without_reading().await?;
    let run = fixture.spawn("send_tcp", data_value!(peer.port, 100u64, LARGE_WRITE));
    let image = fixture.image_of_a_waiting_write().await?;

    let (restored, result) = fixture.crash_after(image, run).await?;
    assert!(
        waiting_write(&fixture.oplog().await?, restored).is_some(),
        "the start used an image of a write that waits"
    );
    let accepted = result
        .strip_prefix(&format!("{} ", heap_checksum(1)))
        .and_then(|rest| rest.strip_suffix(" connection-broken"))
        .unwrap_or_else(|| panic!("the send reports the loss: {result}"))
        .parse::<usize>()?;
    assert!(accepted < LARGE_WRITE as usize);
    peer.read();
    let received = peer.received().await?;
    assert_sent_once(received.len(), FIRST_WRITE.len() + accepted);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&result))
        .await?;
    assert_eq!(peer.received().await?.len(), received.len());
    Ok(())
}

/// Both streams of one socket are open in the image: a write waits, and the guest read only the first
/// bytes of a chunk. The other bytes come from the image, and both streams then report the loss.
#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn both_directions_of_a_tcp_socket_continue_from_one_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut peer = BytePeer::start_without_reading().await?;
    let run = fixture.spawn("exchange_tcp", data_value!(peer.port, 2u32, LARGE_WRITE));
    let mut connection = peer.connection().await?;
    connection.write_all(b"hello").await?;
    let image = fixture.image_of_a_waiting_write().await?;

    let (restored, result) = fixture.crash_after(image, run).await?;
    let oplog = fixture.oplog().await?;
    let restored_image = oplog
        .iter()
        .find(|entry| entry.oplog_index == restored)
        .and_then(open_entries)
        .expect("the image that the start used");
    for function in [RECEIVE, SEND] {
        let [call] = oplog.starts_of(function)[..] else {
            panic!("one call of {function}")
        };
        assert!(
            restored_image.calls.contains(&call.oplog_index),
            "{function} is open in the image"
        );
    }
    assert!(
        waiting_write(&oplog, restored).is_some(),
        "the start used an image of a write that waits"
    );
    let chunk = oplog.starts_of(RECEIVE_CHUNK)[0].oplog_index;
    assert!(
        oplog.call(chunk).ends[0].oplog_index < restored,
        "the guest had the first bytes of the chunk before the image"
    );
    let accepted = result
        .strip_prefix(&format!("{} \"he\" ", heap_checksum(1)))
        .and_then(|rest| rest.strip_suffix(" connection-broken \"llo\" connection-broken"))
        .unwrap_or_else(|| panic!("the rest of the chunk and the loss of both streams: {result}"))
        .parse::<usize>()?;
    assert!(accepted < LARGE_WRITE as usize);
    peer.read();
    let received = peer.received().await?;
    assert_sent_once(received.len(), accepted);
    fixture
        .assert_full_replay_gives(std::slice::from_ref(&result))
        .await?;
    assert_eq!(peer.received().await?.len(), received.len());
    Ok(())
}

/// The invocation that made the `receive` call has ended, and the agent kept the stream. No
/// invocation in flight can start its task again, so the image waits.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_tcp_stream_of_an_earlier_invocation_postpones_the_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_fixture(
        deps,
        last_unique_id,
        host_api_tests,
        "SerialWaiter",
        frequent_images,
    )
    .await?;
    let mut images = image_decline_logs::subscribe(&fixture.worker_id.agent_id);
    let mut peer = BytePeer::start().await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent_id,
            "keep_tcp",
            data_value!(peer.port),
        )
        .await?;
    let mut connection = peer.connection().await?;
    let run = fixture.spawn("receive_kept_tcp", data_value!(3000u64));
    let timer = fixture.timer(1).await?;
    let oplog = fixture.oplog().await?;
    postponed_after(
        &mut images,
        &oplog,
        timer,
        "an open TCP stream belongs to no invocation in flight",
    )
    .await?;
    connection.write_all(b"late").await?;
    drop(connection);
    assert_eq!(
        run.await??.into_typed::<String>()?,
        format!("{} \"late\" closed", heap_checksum(1))
    );
    assert_eq!(images_in_flight(&fixture.oplog().await?), []);
    assert_eq!(peer.received().await?, b"");
    Ok(())
}
