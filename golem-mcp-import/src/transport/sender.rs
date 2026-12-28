//! Single-attempt HTTP dispatch with host-owned admission and accounting.

use super::{HttpSend, TransportError};
use bytes::Bytes;
use http::{Request, Response, Uri};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::error::Error;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub trait HttpPolicy: Send {
    type Error: From<TransportError> + Send;

    /// Recheck the calling context's authority, then charge one HTTP attempt.
    /// Denied requests must not consume quota. Do not admit replayed effects.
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

/// Refuses a name when any of its addresses is refused. The client connects only to the
/// returned addresses, so a later DNS answer cannot change the destination.
struct CheckedResolver(AddressCheck);

#[derive(Debug, thiserror::Error)]
#[error("the address of the server is not allowed")]
struct AddressRefused;

impl Resolve for CheckedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allows = self.0.clone();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if !addresses.iter().all(|address| allows(address.ip())) {
                return Err(AddressRefused.into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_address_refused(error: &reqwest::Error) -> bool {
    std::iter::successors(Some(error as &(dyn Error + 'static)), |error| {
        (*error).source()
    })
    .any(|error| error.is::<AddressRefused>())
}

/// A cloneable, contract-preserving HTTP client for sharing connection pools.
/// Its underlying reqwest client cannot be supplied by callers.
#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    allows: Option<AddressCheck>,
}

impl HttpClient {
    pub fn new() -> Result<Self, TransportError> {
        Self::build(reqwest::Client::builder())
    }

    pub fn with_root_certificate(
        certificate: reqwest::Certificate,
    ) -> Result<Self, TransportError> {
        Self::build(reqwest::Client::builder().add_root_certificate(certificate))
    }

    /// A client for requests that must not be lost, to servers that a user chose.
    ///
    /// Each request opens its own connection, because a pooled one that the server closed in the
    /// meantime would lose the request and leave its result unknown. A server that does not
    /// accept a connection within `connect_timeout` is `Unreachable`. Without this limit, only
    /// the limit of the whole operation ends the attempt, and its result is unknown. A server at
    /// an address that `allows` refuses is `Denied`.
    pub fn with_new_connections(
        connect_timeout: Duration,
        allows: AddressCheck,
        root_certificate: Option<reqwest::Certificate>,
    ) -> Result<Self, TransportError> {
        let builder = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .pool_max_idle_per_host(0)
            .dns_resolver(Arc::new(CheckedResolver(allows.clone())));
        let client = Self::build(match root_certificate {
            Some(certificate) => builder.add_root_certificate(certificate),
            None => builder,
        })?;
        Ok(Self {
            allows: Some(allows),
            ..client
        })
    }

    fn build(builder: reqwest::ClientBuilder) -> Result<Self, TransportError> {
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
            .map(|client| Self {
                client,
                allows: None,
            })
            .map_err(|_| TransportError::Configuration("HTTP client initialization failed".into()))
    }

    /// The client does not resolve a host that is an address, so the resolver cannot check it.
    fn refuses_literal(&self, url: &url::Url) -> bool {
        let address = match url.host() {
            Some(url::Host::Ipv4(address)) => IpAddr::V4(address),
            Some(url::Host::Ipv6(address)) => IpAddr::V6(address),
            _ => return false,
        };
        self.allows.as_ref().is_some_and(|allows| !allows(address))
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
        if self.client.refuses_literal(request.url()) {
            return Err(TransportError::Denied.into());
        }
        self.policy.admit(&target).await?;
        let response = self.client.client.execute(request).await.map_err(|error| {
            if is_address_refused(&error) {
                TransportError::Denied
            } else if error.is_connect() {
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
