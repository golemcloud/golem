//! Single-attempt HTTP dispatch with host-owned admission and accounting.

use super::{HttpSend, TransportError};
use bytes::Bytes;
use http::{Request, Response, Uri};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub trait HttpPolicy: Send {
    type Error: From<TransportError> + Send;

    /// Recheck the calling context's authority, then charge one HTTP attempt.
    /// Denied requests must not consume quota, so a client with an [`AddressCheck`] applies it
    /// first. Do not admit replayed effects.
    fn admit(&mut self, target: &Uri) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The client cannot be supplied externally: its retry, redirect, proxy, and
/// decoding settings are part of the durable host's dispatch contract.
pub struct HttpSender<P> {
    client: HttpClient,
    policy: P,
}

/// Decides whether the host may connect to an address.
pub type AddressCheck = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Answers every name with the addresses that were checked for the one request of its client,
/// so another DNS answer cannot change the destination.
struct CheckedAddresses(Vec<SocketAddr>);

impl Resolve for CheckedAddresses {
    fn resolve(&self, _: Name) -> Resolving {
        let addresses: Addrs = Box::new(self.0.clone().into_iter());
        Box::pin(std::future::ready(Ok(addresses)))
    }
}

struct NewConnections {
    connect_timeout: Duration,
    allows: AddressCheck,
    root_certificate: Option<reqwest::Certificate>,
}

impl NewConnections {
    /// A client for one request to `url`. Refuses a host when any of its addresses is refused.
    async fn client(&self, url: &url::Url) -> Result<reqwest::Client, TransportError> {
        let started = tokio::time::Instant::now();
        let addresses: Vec<SocketAddr> = match url.host() {
            Some(url::Host::Ipv4(address)) => vec![(address, 0).into()],
            Some(url::Host::Ipv6(address)) => vec![(address, 0).into()],
            Some(url::Host::Domain(name)) => {
                tokio::time::timeout(self.connect_timeout, tokio::net::lookup_host((name, 0)))
                    .await
                    .map_err(|_| TransportError::Unreachable)?
                    .map_err(|_| TransportError::Unreachable)?
                    .collect()
            }
            None => return Err(TransportError::InvalidInput("missing HTTP host".into())),
        };
        if !addresses.iter().all(|address| (self.allows)(address.ip())) {
            return Err(TransportError::Denied);
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.connect_timeout.saturating_sub(started.elapsed()))
            .dns_resolver(Arc::new(CheckedAddresses(addresses)));
        if let Some(certificate) = &self.root_certificate {
            builder = builder.add_root_certificate(certificate.clone());
        }
        // Nothing was sent, so the caller must be able to keep what the request would use up.
        build(builder).map_err(|_| TransportError::Unreachable)
    }
}

#[derive(Clone)]
enum Connections {
    Pooled(reqwest::Client),
    New(Arc<NewConnections>),
}

/// A cloneable, contract-preserving HTTP client. Clones share a connection pool, unless the
/// client opens a new connection for each request.
/// Its underlying reqwest client cannot be supplied by callers.
#[derive(Clone)]
pub struct HttpClient(Connections);

fn build(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, TransportError> {
    builder
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .no_proxy()
        .referer(false)
        .build()
        .map_err(|_| TransportError::Configuration("HTTP client initialization failed".into()))
}

impl HttpClient {
    pub fn new() -> Result<Self, TransportError> {
        Ok(Self(Connections::Pooled(
            build(reqwest::Client::builder())?,
        )))
    }

    pub fn with_root_certificate(
        certificate: reqwest::Certificate,
    ) -> Result<Self, TransportError> {
        let builder = reqwest::Client::builder().add_root_certificate(certificate);
        Ok(Self(Connections::Pooled(build(builder)?)))
    }

    /// A client for requests that must not be lost, to servers that a user chose.
    ///
    /// Each request opens its own connection, because a pooled one that the server closed in the
    /// meantime would lose the request and leave its result unknown. A server that does not
    /// accept a connection within `connect_timeout`, including the DNS lookup, is `Unreachable`.
    /// Without this limit, only the limit of the whole operation ends the attempt, and its result
    /// is unknown. A server at an address that `allows` refuses is `Denied`. The policy must
    /// admit the request within `connect_timeout` from the start of the DNS lookup, or the
    /// request is `NotSent`. An attempt that does not connect thus ends within twice the
    /// `connect_timeout`.
    pub fn with_new_connections(
        connect_timeout: Duration,
        allows: AddressCheck,
        root_certificate: Option<reqwest::Certificate>,
    ) -> Self {
        Self(Connections::New(Arc::new(NewConnections {
            connect_timeout,
            allows,
            root_certificate,
        })))
    }

    pub fn sender<P: HttpPolicy>(&self, policy: P) -> HttpSender<P> {
        HttpSender {
            client: self.clone(),
            policy,
        }
    }
}

impl<P: HttpPolicy> HttpSender<P> {
    pub fn new(policy: P) -> Result<Self, TransportError> {
        Ok(HttpClient::new()?.sender(policy))
    }

    pub fn with_root_certificate(
        policy: P,
        certificate: reqwest::Certificate,
    ) -> Result<Self, TransportError> {
        Ok(HttpClient::with_root_certificate(certificate)?.sender(policy))
    }
}

impl<P: HttpPolicy> HttpSend for HttpSender<P> {
    type Body = reqwest::Body;
    type Error = P::Error;

    async fn send(&mut self, request: Request<Bytes>) -> Result<Response<Self::Body>, Self::Error> {
        let target = request.uri().clone();
        let request = reqwest::Request::try_from(request)
            .map_err(|_| TransportError::InvalidInput("invalid HTTP request".into()))?;
        let admit = self.policy.admit(&target);
        let client = match &self.client.0 {
            Connections::Pooled(client) => {
                admit.await?;
                client.clone()
            }
            Connections::New(connections) => {
                let started = tokio::time::Instant::now();
                let client = connections.client(request.url()).await?;
                // Without its own limit, a slow admission could use up the time of the whole
                // operation, and the caller could not tell that nothing was sent.
                tokio::time::timeout_at(started + connections.connect_timeout, admit)
                    .await
                    .map_err(|_| TransportError::NotSent("its admission timed out".into()))??;
                client
            }
        };
        let response = client.execute(request).await.map_err(|error| {
            if error.is_connect() {
                TransportError::Unreachable
            } else {
                TransportError::Network
            }
        })?;
        Ok(response.into())
    }
}

#[cfg(test)]
mod tests;
