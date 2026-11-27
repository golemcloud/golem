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
use tokio::sync::Semaphore;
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
enum Answer {
    /// An empty `200 OK` to each request.
    Always,
    /// No answer.
    Never,
    /// An empty `200 OK` to each request, once the test adds a permit for it to the gate.
    Gated(Arc<Semaphore>),
}

/// A TCP peer on `127.0.0.1` that counts its connections and records the target of each HTTP
/// request it reads.
pub(crate) struct TcpPeer {
    pub(crate) port: u16,
    connections: Arrivals,
    requests: Arc<Mutex<Vec<String>>>,
    _task: AbortOnDropHandle<()>,
}

impl TcpPeer {
    pub(crate) async fn answering() -> anyhow::Result<Self> {
        Self::start(Answer::Always).await
    }

    pub(crate) async fn silent() -> anyhow::Result<Self> {
        Self::start(Answer::Never).await
    }

    /// A peer that answers a request only for a permit the test adds to `gate`.
    pub(crate) async fn gated(gate: Arc<Semaphore>) -> anyhow::Result<Self> {
        Self::start(Answer::Gated(gate)).await
    }

    async fn start(answer: Answer) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let connections = Arrivals::default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let answer = Arc::new(answer);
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
                                requests.lock().unwrap().push(target);
                                match answer.as_ref() {
                                    Answer::Never => continue,
                                    Answer::Always => {}
                                    // A permit goes only to a request whose client still waits:
                                    // a client that gave up closes the connection meanwhile.
                                    Answer::Gated(gate) => loop {
                                        tokio::select! {
                                            permit = gate.acquire() => match permit {
                                                Ok(permit) => {
                                                    permit.forget();
                                                    break;
                                                }
                                                Err(_) => return,
                                            },
                                            read = stream.read(&mut buffer) => match read {
                                                Ok(n @ 1..) => {
                                                    received.extend_from_slice(&buffer[..n])
                                                }
                                                _ => return,
                                            },
                                        }
                                    },
                                }
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                                    .await;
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
