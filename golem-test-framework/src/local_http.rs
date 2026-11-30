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

use anyhow::Context;
use axum::Router;
use std::collections::HashMap;
use std::future::Future;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

/// An in-process HTTP stub that a test component calls. Dropping it stops the server.
pub struct LocalHttpServer {
    port: u16,
    _task: AbortOnDropHandle<()>,
}

impl LocalHttpServer {
    /// Binds `127.0.0.1:0` and serves `router` in the current tracing span.
    pub async fn serve(router: Router) -> anyhow::Result<Self> {
        Self::serve_on("127.0.0.1:0", router).await
    }

    /// Binds `0.0.0.0:0` and serves `router` in the current tracing span, for a stub that executors
    /// in other processes reach.
    pub async fn serve_on_all_interfaces(router: Router) -> anyhow::Result<Self> {
        Self::serve_on("0.0.0.0:0", router).await
    }

    async fn serve_on(address: &str, router: Router) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(address)
            .await
            .context("bind local HTTP server")?;
        let port = listener.local_addr()?.port();
        let task = AbortOnDropHandle::new(tokio::spawn(
            async move {
                axum::serve(listener, router)
                    .await
                    .expect("serve local HTTP server");
            }
            .in_current_span(),
        ));
        Ok(Self { port, _task: task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `PORT` environment variable that a test component reads to reach this server.
    pub fn env(&self) -> HashMap<String, String> {
        HashMap::from([("PORT".to_string(), self.port.to_string())])
    }

    /// `http://127.0.0.1:{port}{path}`
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

/// A TCP server for tests that write the HTTP response bytes themselves, such as a stalled body,
/// a trickled chunk or a held response. Dropping it stops accepting connections; a connection
/// task that already runs goes on.
pub struct RawHttpServer {
    port: u16,
    _task: AbortOnDropHandle<()>,
}

impl RawHttpServer {
    /// Binds `0.0.0.0:0` and calls `handler` for each accepted connection, in the accept loop,
    /// so the code before the handler's `async` block runs in accept order. The returned
    /// future runs in its own task, in the current tracing span. When it fails, its error goes
    /// to `errors`, which is usually the channel the test reads its own signals from.
    pub async fn serve<T, F, Fut>(
        errors: UnboundedSender<anyhow::Result<T>>,
        mut handler: F,
    ) -> anyhow::Result<Self>
    where
        T: Send + 'static,
        F: FnMut(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let listener = TcpListener::bind("0.0.0.0:0")
            .await
            .context("bind raw HTTP server")?;
        let port = listener.local_addr()?.port();
        let task = AbortOnDropHandle::new(tokio::spawn(
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let connection = handler(stream);
                    let errors = errors.clone();
                    tokio::spawn(
                        async move {
                            if let Err(error) = connection.await {
                                let _ = errors.send(Err(error));
                            }
                        }
                        .in_current_span(),
                    );
                }
            }
            .in_current_span(),
        ));
        Ok(Self { port, _task: task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `PORT` environment variable that a test component reads to reach this server.
    pub fn env(&self) -> HashMap<String, String> {
        HashMap::from([("PORT".to_string(), self.port.to_string())])
    }
}

/// Reads from `stream` until the end of the request head (`\r\n\r\n`) or the end of the
/// stream, and returns the bytes read, which may include the start of the body.
pub async fn read_request_headers(stream: &mut TcpStream) -> anyhow::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    Ok(request)
}
