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

//! Test peers that count the attempts that reach them.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

/// The source addresses of the attempts that reached a peer, in arrival order, and the
/// addresses of the test's own fence attempts among them.
#[derive(Clone, Default)]
struct Arrivals {
    arrived: Arc<Mutex<Vec<SocketAddr>>>,
    fences: Arc<Mutex<Vec<SocketAddr>>>,
}

impl Arrivals {
    fn record(&self, from: SocketAddr) {
        self.arrived.lock().unwrap().push(from);
    }

    /// The attempts that arrived, without the fences.
    fn count(&self) -> usize {
        let fences = self.fences.lock().unwrap();
        self.arrived
            .lock()
            .unwrap()
            .iter()
            .filter(|from| !fences.contains(from))
            .count()
    }

    /// Waits until the fence attempt from `fence` arrived. The peer takes its attempts in
    /// arrival order, so every attempt that reached it before the fence is counted then.
    async fn settled(&self, fence: SocketAddr) -> anyhow::Result<usize> {
        self.fences.lock().unwrap().push(fence);
        tokio::time::timeout(Duration::from_secs(30), async {
            while !self.arrived.lock().unwrap().contains(&fence) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(self.count())
    }
}

/// The target of the HTTP request line in `segment`, if it has one.
fn request_target(segment: &[u8]) -> Option<String> {
    String::from_utf8_lossy(segment).lines().find_map(|line| {
        let mut parts = line.split(' ');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(method), Some(target), Some(version), None)
                if !method.is_empty()
                    && method.bytes().all(|b| b.is_ascii_uppercase())
                    && version.starts_with("HTTP/1.") =>
            {
                Some(target.to_string())
            }
            _ => None,
        }
    })
}

/// How a [`TcpPeer`] answers the HTTP requests it reads.
#[derive(Clone)]
enum Answer {
    /// An empty `200 OK` to each request.
    Always,
    /// No answer.
    Never,
    /// An empty `200 OK` to each request whose target starts with `path`, once the test released
    /// the peer, and no answer to other requests.
    Gated {
        path: &'static str,
        released: watch::Receiver<bool>,
    },
}

/// A TCP peer on `127.0.0.1` that counts its connections and records the target of each HTTP
/// request it reads. An answer closes its connection, so each request needs a connection of its
/// own and the connections count every request.
pub(crate) struct TcpPeer {
    pub(crate) port: u16,
    connections: Arrivals,
    requests: Arc<Mutex<Vec<String>>>,
    release: watch::Sender<bool>,
    _task: AbortOnDropHandle<()>,
}

impl TcpPeer {
    pub(crate) async fn answering() -> anyhow::Result<Self> {
        Self::start(|_| Answer::Always).await
    }

    pub(crate) async fn silent() -> anyhow::Result<Self> {
        Self::start(|_| Answer::Never).await
    }

    /// A peer that answers the requests to `path` once [`Self::release`] is called, and never
    /// answers other requests. A request that a client sends again after it gave up is answered
    /// as well.
    pub(crate) async fn gated(path: &'static str) -> anyhow::Result<Self> {
        Self::start(|released| Answer::Gated { path, released }).await
    }

    /// Lets a gated peer answer the requests to its path, the waiting ones and the later ones.
    pub(crate) fn release(&self) {
        self.release.send_replace(true);
    }

    async fn start(answer: impl FnOnce(watch::Receiver<bool>) -> Answer) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let connections = Arrivals::default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (release, released) = watch::channel(false);
        let answer = answer(released);
        let task = {
            let connections = connections.clone();
            let requests = requests.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, from)) = listener.accept().await {
                    connections.record(from);
                    let requests = requests.clone();
                    let answer = answer.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 4096];
                        let mut received = Vec::new();
                        while let Ok(n @ 1..) = stream.read(&mut buffer).await {
                            received.extend_from_slice(&buffer[..n]);
                            // Each segment up to a blank line is a request head or the end of
                            // a chunked request body; only a request line makes a request.
                            while let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let segment: Vec<u8> = received.drain(..end + 4).collect();
                                let Some(target) = request_target(&segment) else {
                                    continue;
                                };
                                requests.lock().unwrap().push(target.clone());
                                let answers = match &answer {
                                    Answer::Never => false,
                                    Answer::Always => true,
                                    Answer::Gated { path, released } => {
                                        target.starts_with(path)
                                            && released.clone().wait_for(|r| *r).await.is_ok()
                                    }
                                };
                                if !answers {
                                    continue;
                                }
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                    )
                                    .await;
                                // The client closes the connection after the answer. Reading
                                // to its end leaves no unread byte, which would reset it.
                                let _ = stream.shutdown().await;
                                while let Ok(1..) = stream.read(&mut buffer).await {}
                                return;
                            }
                        }
                    });
                }
            })
        };
        Ok(Self {
            port,
            connections,
            requests,
            release,
            _task: AbortOnDropHandle::new(task),
        })
    }

    /// Waits until the peer read a request whose target starts with `path`.
    pub(crate) async fn wait_for_request(&self, path: &str) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !self
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|target| target.starts_with(path))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// The connections the peer accepted, once every connection made before this call is
    /// accepted.
    pub(crate) async fn connections(&self) -> anyhow::Result<usize> {
        let fence = TcpStream::connect(("127.0.0.1", self.port)).await?;
        self.connections.settled(fence.local_addr()?).await
    }

    /// Waits until the peer accepted `count` connections.
    pub(crate) async fn wait_for(&self, count: usize) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.connections.count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }
}

/// A UDP peer on `127.0.0.1` that counts the datagrams it receives.
pub(crate) struct UdpPeer {
    pub(crate) port: u16,
    datagrams: Arrivals,
    _task: AbortOnDropHandle<()>,
}

impl UdpPeer {
    pub(crate) async fn start() -> anyhow::Result<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let port = socket.local_addr()?.port();
        let datagrams = Arrivals::default();
        let task = {
            let datagrams = datagrams.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                while let Ok((_, from)) = socket.recv_from(&mut buffer).await {
                    datagrams.record(from);
                }
            })
        };
        Ok(Self {
            port,
            datagrams,
            _task: AbortOnDropHandle::new(task),
        })
    }

    /// The datagrams the peer received, once every datagram sent to it on the loopback before
    /// this call is received.
    pub(crate) async fn datagrams(&self) -> anyhow::Result<usize> {
        let fence = UdpSocket::bind("127.0.0.1:0").await?;
        fence.send_to(b"fence", ("127.0.0.1", self.port)).await?;
        self.datagrams.settled(fence.local_addr()?).await
    }

    /// Waits until the peer received `count` datagrams.
    pub(crate) async fn wait_for(&self, count: usize) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.datagrams.count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }
}
