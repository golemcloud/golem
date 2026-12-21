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

use super::{
    BodyLengthError, ConfiguredS3BlobStorageFactory, ContentRange, RETRIABLE_SERVICE_ERROR_CODES,
    S3BlobStorage, S3BlobStorageFactory, S3StartupNamespace, cut_range, parse_content_range,
    ranged_object_size, read_body,
};
use crate::config::{S3BlobStorageConfig, S3BlobStorageCredentialsConfig};
use crate::replayable_stream::ReplayableStream;
use crate::storage::blob::memory::{InMemoryBlobStorage, InMemoryS3BlobStorageFactory};
use crate::storage::blob::{
    BlobFailure, BlobMissingError, BlobNameError, BlobRangeError, BlobRefusal, BlobStorage,
    BlobStorageNamespace, ExistsResult, ListedBlob, PutIfAbsent, agent_path_segment, join_blob_key,
    join_blob_path, normalized_blob_path,
};
use anyhow::anyhow;
use aws_runtime::retries::classifiers::{THROTTLING_ERRORS, TRANSIENT_ERRORS};
use aws_sdk_s3::config::http::{HttpRequest, HttpResponse};
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, StalledStreamProtectionConfig,
};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error;
use aws_sdk_s3::primitives::SdkBody;
use aws_smithy_runtime_api::client::http::{
    HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn,
};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::retries::ErrorKind;
use aws_smithy_runtime_api::http::StatusCode;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Response, StatusCode as ServerStatus};
use axum::routing::put;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentFingerprint, AgentId};
use golem_common::widen_infallible;
use http_body::Frame;
use http_body_util::StreamBody;
use pretty_assertions::assert_eq;
use std::collections::TryReserveError;
use std::convert::Infallible;
use std::fmt::{Debug, Formatter};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use test_r::{test, timeout};
use tracing::instrument::WithSubscriber;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, span};
use uuid::Uuid;

/// A request that the scripted transport received.
#[derive(Debug, Clone)]
struct SentRequest {
    method: String,
    uri: String,
    authorization: Option<Arc<str>>,
    range: Option<String>,
    copy_source: Option<String>,
    if_none_match: Option<String>,
    if_match: Option<String>,
    body: String,
}

impl SentRequest {
    fn from_http(request: &HttpRequest) -> Self {
        Self {
            method: request.method().to_string(),
            uri: request.uri().to_string(),
            authorization: request.headers().get("authorization").map(Arc::from),
            range: request.headers().get("range").map(str::to_string),
            copy_source: request
                .headers()
                .get("x-amz-copy-source")
                .map(str::to_string),
            if_none_match: request.headers().get("if-none-match").map(str::to_string),
            if_match: request.headers().get("if-match").map(str::to_string),
            body: request
                .body()
                .bytes()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default(),
        }
    }

    fn is_list_objects(&self) -> bool {
        self.method == "GET" && self.uri.contains("list-type=2")
    }

    fn is_delete_objects(&self) -> bool {
        self.method == "POST" && self.uri.contains("?delete")
    }

    fn object_uri(&self) -> &str {
        self.uri.split_once('?').map_or(&self.uri, |(uri, _)| uri)
    }

    /// Gives the keys in the body of a `DeleteObjects` request, in the order of the body.
    fn deleted_keys(&self) -> Vec<String> {
        self.body
            .split("<Key>")
            .skip(1)
            .filter_map(|part| part.split_once("</Key>").map(|(key, _)| key.to_string()))
            .collect()
    }
}

/// The response of the scripted transport to one request.
///
/// The response has a `Content-Length` only when `content_length` is set. When `body_reads` is
/// set, the body is one frame, and a read of that frame adds 1 to it. Else, when `frame_bytes` is
/// set, the body is frames of that number of bytes, and the last frame can be shorter, as a body
/// from S3 comes in many frames. Else, the body is one frame. When `transport_error` is set, the
/// transport gives that error and no response. When `pending` is set, the transport never finishes.
struct Answer {
    status: u16,
    content_range: Option<&'static str>,
    content_length: Option<usize>,
    last_modified: Option<&'static str>,
    body_reads: Option<Arc<AtomicUsize>>,
    frame_bytes: Option<usize>,
    body: String,
    transport_error: Option<ConnectorError>,
    pending: bool,
    pending_body: bool,
    response_headers: Option<http::HeaderMap>,
}

impl Answer {
    fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_range: None,
            content_length: None,
            last_modified: None,
            body_reads: None,
            frame_bytes: None,
            body: body.into(),
            transport_error: None,
            pending: false,
            pending_body: false,
            response_headers: None,
        }
    }

    fn with_etag(mut self, etag: &'static str) -> Self {
        self.response_headers
            .get_or_insert_with(http::HeaderMap::new)
            .insert("etag", http::HeaderValue::from_static(etag));
        self
    }

    /// The response to a `HEAD` of an object that is in the bucket. `get_metadata` reads the
    /// time of the last change of the object from the header, so a response without it makes
    /// `get_metadata` panic.
    fn object_head() -> Self {
        Self {
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            ..Self::new(200, "")
        }
    }

    /// An error of the transport, in place of a response.
    fn transport_error(error: ConnectorError) -> Self {
        Self {
            transport_error: Some(error),
            ..Self::new(0, "")
        }
    }

    fn pending() -> Self {
        Self {
            pending: true,
            ..Self::new(0, "")
        }
    }

    fn partial(content_range: Option<&'static str>, body: &str) -> Self {
        Self {
            content_range,
            ..Self::new(206, body)
        }
    }

    /// The full object with the status 200 and its `Content-Length`, the response of a server
    /// that ignores the range. The backend uses the body as the full object. A read of the body
    /// adds 1 to `body_reads`.
    fn whole_object(body: &str, body_reads: &Arc<AtomicUsize>) -> Self {
        Self {
            content_length: Some(body.len()),
            body_reads: Some(body_reads.clone()),
            ..Self::new(200, body)
        }
    }

    /// Gives the HTTP response. When the script gave an error of the transport in place of a
    /// response, gives that error and no response.
    fn into_response(mut self) -> Result<HttpResponse, ConnectorError> {
        match self.transport_error.take() {
            Some(error) => Err(error),
            None => Ok(self.into_http_response()),
        }
    }

    fn into_http_response(mut self) -> HttpResponse {
        let status = StatusCode::try_from(self.status).unwrap();
        let content_range = self.content_range;
        let content_length = self.content_length;
        let last_modified = self.last_modified;
        let response_headers = self.response_headers.take();
        let mut response = HttpResponse::new(status, self.into_body());
        response
            .headers_mut()
            .insert("content-type", "application/xml");
        if let Some(content_range) = content_range {
            response
                .headers_mut()
                .insert("content-range", content_range);
        }
        if let Some(content_length) = content_length {
            response
                .headers_mut()
                .insert("content-length", content_length.to_string());
        }
        if let Some(last_modified) = last_modified {
            response
                .headers_mut()
                .insert("last-modified", last_modified);
        }
        if let Some(headers) = response_headers {
            let mut response = response.try_into_http1x().unwrap();
            response.headers_mut().extend(headers);
            return HttpResponse::try_from(response).unwrap();
        }
        response
    }

    /// Gives the body as one frame. When `body_reads` is set, a read of that frame adds 1 to
    /// it. Else, when `frame_bytes` is set, gives the body as frames of that number of bytes.
    fn into_body(self) -> SdkBody {
        if self.pending_body {
            return SdkBody::from_body_1_x(StreamBody::new(futures::stream::pending::<
                Result<Frame<Bytes>, Infallible>,
            >()));
        }
        match (self.body_reads, self.frame_bytes) {
            (Some(body_reads), _) => SdkBody::from_body_1_x(StreamBody::new(
                futures::stream::iter([Ok::<_, Infallible>(Frame::data(Bytes::from(self.body)))])
                    .inspect(move |_| {
                        body_reads.fetch_add(1, Ordering::SeqCst);
                    }),
            )),
            (None, Some(frame_bytes)) => {
                let body = Bytes::from(self.body);
                let frames = body
                    .chunks(frame_bytes.max(1))
                    .map(|frame| Ok::<_, Infallible>(Frame::data(body.slice_ref(frame))))
                    .collect::<Vec<_>>();
                SdkBody::from_body_1_x(StreamBody::new(futures::stream::iter(frames)))
            }
            (None, None) => SdkBody::from(self.body),
        }
    }
}

type Script = dyn Fn(&SentRequest, usize) -> Answer + Send + Sync;

type SentRequests = Arc<Mutex<Vec<SentRequest>>>;

/// An HTTP transport that records each request and sends the response that a script gives for
/// it. When the script gives an error of the transport in place of a response, the transport
/// gives that error and sends no response.
///
/// The script gets the request and the number of requests before it.
#[derive(Clone)]
struct ScriptedTransport {
    requests: SentRequests,
    script: Arc<Script>,
}

impl Debug for ScriptedTransport {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScriptedTransport")
    }
}

impl HttpConnector for ScriptedTransport {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let sent = SentRequest::from_http(&request);
        let earlier = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(sent.clone());
            requests.len() - 1
        };
        let answer = (self.script)(&sent, earlier);
        if answer.pending {
            HttpConnectorFuture::new(std::future::pending())
        } else {
            HttpConnectorFuture::ready(answer.into_response())
        }
    }
}

/// Makes an S3 blob storage that sends its requests to a script.
///
/// The SDK does not retry, so each attempt of the blob storage is one request. The blob storage
/// makes 3 attempts with a delay of 1 ms.
fn scripted_storage(
    object_prefix: &str,
    script: impl Fn(&SentRequest, usize) -> Answer + Send + Sync + 'static,
) -> (S3BlobStorage, SentRequests) {
    scripted_storage_with(RetryConfig::disabled(), 3, object_prefix, script)
}

/// Makes an S3 blob storage that sends its requests to a script.
///
/// `sdk_retries` is the retry setting of the AWS SDK, which retries inside one attempt of the
/// blob storage. `attempts` is the number of attempts of the blob storage. The client reads no
/// environment, no profile file and no instance metadata. The blob storage waits 1 ms between
/// its attempts.
fn scripted_storage_with(
    sdk_retries: RetryConfig,
    attempts: u32,
    object_prefix: &str,
    script: impl Fn(&SentRequest, usize) -> Answer + Send + Sync + 'static,
) -> (S3BlobStorage, SentRequests) {
    let transport = ScriptedTransport {
        requests: Arc::default(),
        script: Arc::new(script),
    };
    let requests = transport.requests.clone();
    let connector = SharedHttpConnector::new(transport);
    let sdk_config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url("http://s3.test")
        .force_path_style(true)
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .retry_config(sdk_retries)
        .timeout_config(TimeoutConfig::disabled())
        .stalled_stream_protection(StalledStreamProtectionConfig::disabled())
        .http_client(http_client_fn(move |_, _| connector.clone()))
        .build();
    let mut config = S3BlobStorageConfig {
        object_prefix: object_prefix.to_string(),
        ..Default::default()
    };
    config.retries.max_attempts = attempts;
    config.retries.min_delay = Duration::from_millis(1);
    config.retries.max_delay = Duration::from_millis(1);
    config.retries.max_jitter_factor = None;
    (S3BlobStorage::with_sdk_config(config, sdk_config), requests)
}

fn sent(requests: &SentRequests) -> Vec<SentRequest> {
    requests.lock().unwrap().clone()
}

fn constructor_config(jail: &mut figment::Jail) -> S3BlobStorageConfig {
    jail.clear_env();
    jail.create_file("credentials", "").unwrap();
    jail.create_file("aws-config", "").unwrap();
    jail.set_env(
        "AWS_SHARED_CREDENTIALS_FILE",
        jail.directory().join("credentials").display(),
    );
    jail.set_env(
        "AWS_CONFIG_FILE",
        jail.directory().join("aws-config").display(),
    );
    jail.set_env("AWS_EC2_METADATA_DISABLED", true);
    S3BlobStorageConfig {
        region: "us-east-1".to_string(),
        object_prefix: "objects-not-the-startup-bucket".to_string(),
        compilation_cache_bucket: "startup-probe-only".to_string(),
        components_bucket: "component-objects-only".to_string(),
        aws_endpoint_url: Some("abcde://nota#url".to_string()),
        aws_credentials: Some(S3BlobStorageCredentialsConfig::new(
            "constructor-fixture",
            "constructor-fixture",
            "constructor-fixture",
        )),
        aws_path_style: Some(true),
        ..Default::default()
    }
}

#[test]
fn startup_constructor_rejects_a_shared_bucket_layout() {
    figment::Jail::expect_with(|jail| {
        let mut config = constructor_config(jail);
        config.namespace_prefixes = false;
        config.compilation_cache_bucket = "duplicate-constructor-bucket".to_string();
        config.custom_data_bucket = "duplicate-constructor-bucket".to_string();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                S3BlobStorage::new(config, &[S3StartupNamespace::CompilationCache]),
            )
            .await
            .expect("the constructor watchdog expired")
            .expect_err("a shared bucket layout must fail")
        });
        assert_eq!(
            error.to_string(),
            "blob_storage.config.compilation_cache_bucket and blob_storage.config.custom_data_bucket both name the bucket \"duplicate-constructor-bucket\": give each of them its own bucket, or enable blob_storage.config.namespace_prefixes"
        );
        Ok(())
    });
}

#[test]
fn startup_constructor_propagates_the_selected_bucket_check_failure() {
    figment::Jail::expect_with(|jail| {
        let config = constructor_config(jail);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                S3BlobStorage::new(config, &[S3StartupNamespace::CompilationCache]),
            )
            .await
            .expect("the constructor watchdog expired")
            .expect_err("the invalid endpoint must fail")
        });
        assert!(error.to_string().contains("aws_endpoint_url"));
        Ok(())
    });
}

fn with_startup_constructor<F: Future<Output = ()>>(
    script: impl Fn(&SentRequest, usize) -> Answer + Send + Sync + 'static,
    check: impl FnOnce(S3BlobStorageConfig, aws_config::ConfigLoader, SentRequests) -> F,
) {
    figment::Jail::expect_with(|jail| {
        let mut config = constructor_config(jail);
        config.aws_endpoint_url = Some("http://s3.test".to_string());
        let transport = ScriptedTransport {
            requests: Arc::default(),
            script: Arc::new(script),
        };
        let requests = transport.requests.clone();
        let connector = SharedHttpConnector::new(transport);
        let loader = aws_config::defaults(BehaviorVersion::latest())
            .timeout_config(TimeoutConfig::disabled())
            .stalled_stream_protection(StalledStreamProtectionConfig::disabled())
            .http_client(http_client_fn(move |_, _| connector.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), check(config, loader, requests))
                .await
                .expect("the whole-constructor watchdog expired");
        });
        Ok(())
    });
}

fn assert_startup_request(request: &SentRequest, bucket: &str, prefix: &str) {
    let uri = url::Url::parse(&request.uri).unwrap();
    let query = uri
        .query_pairs()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(request.method, "GET");
    assert_eq!(uri.path(), format!("/{bucket}/"));
    assert_eq!(
        query.get("list-type").map(|value| value.as_ref()),
        Some("2")
    );
    assert_eq!(query.get("max-keys").map(|value| value.as_ref()), Some("1"));
    assert_eq!(
        query.get("prefix").map(|value| value.as_ref()),
        Some(prefix)
    );
}

#[test]
fn startup_treats_any_response_as_reachable() {
    [200, 301, 403, 404, 503].into_iter().for_each(|status| {
        [false, true].into_iter().for_each(|pending_body| {
            with_startup_constructor(
                move |_, _| Answer {
                    pending_body,
                    ..Answer::new(status, "not an S3 response body")
                },
                |config, loader, requests| async move {
                    ConfiguredS3BlobStorageFactory { loader }
                        .create(config, &[S3StartupNamespace::CompilationCache])
                        .await
                        .expect(
                            "received headers establish reachability regardless of status or body",
                        );
                    let requests = sent(&requests);
                    assert_eq!(requests.len(), 1);
                    assert_eq!(requests[0].authorization, None);
                },
            );
        });
    });

    [false, true].into_iter().for_each(|reachable| {
        with_startup_constructor(
            move |_, _| {
                if reachable {
                    Answer::new(403, "<Error><Code>AccessDenied</Code></Error>")
                } else {
                    Answer::transport_error(ConnectorError::io(Box::new(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "unreachable without credentials",
                    ))))
                }
            },
            |mut config, loader, requests| async move {
                config.aws_credentials = None;
                config.retries.max_attempts = 1;
                let result = ConfiguredS3BlobStorageFactory { loader }
                    .create(config, &[S3StartupNamespace::CompilationCache])
                    .await;
                if reachable {
                    result.expect("a received 403 needs no signing credentials");
                } else {
                    let error = result.expect_err("a connection failure must refuse startup");
                    let cause = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                        .expect("the connection failure must remain in the chain");
                    assert_eq!(cause.kind(), std::io::ErrorKind::ConnectionRefused);
                    assert_eq!(cause.to_string(), "unreachable without credentials");
                }
                let requests = sent(&requests);
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].authorization, None);
            },
        );
    });
}

#[test]
fn startup_accepts_received_non_utf8_headers() {
    with_startup_constructor(
        |_, _| {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "x-object-store",
                http::HeaderValue::from_bytes(b"\xff").unwrap(),
            );
            Answer {
                response_headers: Some(headers),
                ..Answer::new(403, "")
            }
        },
        |config, loader, requests| async move {
            ConfiguredS3BlobStorageFactory { loader }
                .create(config, &[S3StartupNamespace::CompilationCache])
                .await
                .expect("a received response establishes reachability with non-UTF8 headers");
            assert_eq!(sent(&requests).len(), 1);
        },
    );
}

#[test]
fn startup_retries_transport_failures_but_not_received_responses() {
    ["io", "transient-other"].into_iter().for_each(|kind| {
        [false, true].into_iter().for_each(|deadline_in_backoff| {
            with_startup_constructor(
                move |_, earlier| {
                    if earlier == 0 {
                        Answer::transport_error(match kind {
                            "io" => ConnectorError::io(Box::new(std::io::Error::new(
                                std::io::ErrorKind::ConnectionRefused,
                                "transient refusal",
                            ))),
                            "transient-other" => ConnectorError::other(
                                "incomplete message before response headers".into(),
                                Some(ErrorKind::TransientError),
                            ),
                            _ => unreachable!(),
                        })
                    } else {
                        Answer {
                            pending_body: true,
                            ..Answer::new(403, "")
                        }
                    }
                },
                |mut config, loader, requests| async move {
                    config.retries.max_attempts = 3;
                    config.retries.max_jitter_factor = None;
                    config.retries.min_delay =
                        Duration::from_secs(if deadline_in_backoff { 11 } else { 2 });
                    config.retries.max_delay = config.retries.min_delay;
                    let started = tokio::time::Instant::now();
                    let result = ConfiguredS3BlobStorageFactory { loader }
                        .create(config, &[S3StartupNamespace::CompilationCache])
                        .await;
                    if deadline_in_backoff {
                        let error = result.unwrap_err();
                        assert!(
                            error
                                .downcast_ref::<tokio::time::error::Elapsed>()
                                .is_some()
                        );
                        assert_eq!(started.elapsed(), Duration::from_secs(10));
                        assert_eq!(sent(&requests).len(), 1);
                    } else {
                        result.unwrap();
                        assert_eq!(started.elapsed(), Duration::from_secs(2));
                        assert_eq!(sent(&requests).len(), 2);
                    }
                },
            );
        });
    });

    with_startup_constructor(
        |_, earlier| Answer {
            pending: earlier == 0,
            ..Answer::new(403, "")
        },
        |mut config, loader, requests| async move {
            config.retries.max_attempts = 3;
            config.retries.max_jitter_factor = None;
            config.retries.min_delay = Duration::from_secs(2);
            config.retries.max_delay = config.retries.min_delay;
            let loader = loader.timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(1))
                    .build(),
            );
            let started = tokio::time::Instant::now();
            ConfiguredS3BlobStorageFactory { loader }
                .create(config, &[S3StartupNamespace::CompilationCache])
                .await
                .expect("a response after an SDK operation timeout establishes reachability");
            assert_eq!(started.elapsed(), Duration::from_secs(3));
            assert_eq!(sent(&requests).len(), 2);
        },
    );

    ["other", "server", "local"].into_iter().for_each(|kind| {
        with_startup_constructor(
            move |_, _| {
                let source = Box::new(std::io::Error::other("nontransient startup failure"));
                Answer::transport_error(match kind {
                    "other" => ConnectorError::other(source, None),
                    "server" => ConnectorError::other(source, Some(ErrorKind::ServerError)),
                    "local" => ConnectorError::user(source),
                    _ => unreachable!(),
                })
            },
            |mut config, loader, requests| async move {
                config.retries.max_attempts = 3;
                config.retries.max_jitter_factor = None;
                config.retries.min_delay = Duration::from_secs(2);
                config.retries.max_delay = config.retries.min_delay;
                let started = tokio::time::Instant::now();
                let error = ConfiguredS3BlobStorageFactory { loader }
                    .create(config, &[S3StartupNamespace::CompilationCache])
                    .await
                    .expect_err("a nontransient failure must refuse startup");
                assert_eq!(
                    error.root_cause().to_string(),
                    "nontransient startup failure"
                );
                assert_eq!(started.elapsed(), Duration::ZERO);
                assert_eq!(sent(&requests).len(), 1);
            },
        );
    });
}

#[test]
fn construction_rejects_invalid_endpoints_and_retry_jitter_in_both_adapters() {
    [false, true].into_iter().for_each(|namespaces| {
        [
            "abcde://nota#url",
            "http://s3.test/a b",
            "http://s3.test/?query=yes",
            "http://s3.test/#fragment",
            "relative",
            "",
        ]
        .into_iter()
        .for_each(|endpoint| {
            with_startup_constructor(
                |_, _| panic!("an invalid endpoint must not reach the connector"),
                |mut config, loader, requests| async move {
                    config.namespace_prefixes = namespaces;
                    config.aws_endpoint_url = Some(endpoint.into());
                    let real = ConfiguredS3BlobStorageFactory { loader }
                        .create(config.clone(), &[S3StartupNamespace::CompilationCache])
                        .await
                        .unwrap_err();
                    let memory =
                        InMemoryS3BlobStorageFactory::ready(Arc::new(InMemoryBlobStorage::new()))
                            .create(config, &[S3StartupNamespace::CompilationCache])
                            .await
                            .unwrap_err();
                    assert!(real.to_string().contains("aws_endpoint_url"), "{real:#}");
                    assert_eq!(format!("{real:#}"), format!("{memory:#}"));
                    assert!(sent(&requests).is_empty());
                },
            );
        });
    });
    [0.0, -0.5, f64::NAN, f64::INFINITY]
        .into_iter()
        .for_each(|jitter| {
            with_startup_constructor(
                |_, _| panic!("invalid retry jitter must not reach the connector"),
                |mut config, loader, requests| async move {
                    config.retries.max_attempts = 3;
                    config.retries.max_jitter_factor = Some(jitter);
                    let real = ConfiguredS3BlobStorageFactory { loader }
                        .create(config.clone(), &[S3StartupNamespace::CompilationCache])
                        .await
                        .unwrap_err();
                    let memory =
                        InMemoryS3BlobStorageFactory::ready(Arc::new(InMemoryBlobStorage::new()))
                            .create(config, &[S3StartupNamespace::CompilationCache])
                            .await
                            .unwrap_err();
                    assert!(real.to_string().contains("max_jitter_factor"));
                    assert_eq!(real.to_string(), memory.to_string());
                    assert!(sent(&requests).is_empty());
                },
            );
        });
}

#[test]
fn startup_access_check_uses_the_owned_prefix() {
    with_startup_constructor(
        |request, _| {
            if request.method == "GET"
                && request
                    .uri
                    .starts_with("http://s3.test/startup-probe-only/?")
                && request.uri.contains("list-type=2")
                && request.uri.contains("max-keys=1")
                && request
                    .uri
                    .contains("prefix=installation-x%2Fcompilation_cache%2F")
            {
                Answer::new(
                    200,
                    "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                )
            } else {
                Answer::new(403, "<Error><Code>AccessDenied</Code></Error>")
            }
        },
        |mut config, loader, requests| async move {
            config.namespace_prefixes = true;
            config.compilation_cache_bucket = "startup-probe-only".to_string();
            config.object_prefix = "installation-x".to_string();
            S3BlobStorage::with_config_loader(
                config,
                &[S3StartupNamespace::CompilationCache],
                loader,
            )
            .await
            .unwrap();

            let requests = sent(&requests);
            assert_eq!(requests.len(), 1);
            assert_startup_request(
                &requests[0],
                "startup-probe-only",
                "installation-x/compilation_cache/",
            );
        },
    );

    [
        (
            S3StartupNamespace::Components,
            "component-objects-only",
            "installation-x/component_store/",
            "component_store/",
        ),
        (
            S3StartupNamespace::InitialAgentFiles,
            "initial-files-only",
            "installation-x/initial_agent_files/",
            "initial_agent_files/",
        ),
        (
            S3StartupNamespace::OplogPayload,
            "payload-objects-only",
            "installation-x/oplog_payload/",
            "oplog_payload/",
        ),
        (
            S3StartupNamespace::CompilationCache,
            "startup-probe-only",
            "installation-x/compilation_cache/",
            "compilation_cache/",
        ),
    ]
    .into_iter()
    .for_each(|(namespace, bucket, namespaced_prefix, root_prefix)| {
        [
            (true, "installation-x", namespaced_prefix),
            (true, "", root_prefix),
            (false, "installation-x", "installation-x/"),
            (false, "", ""),
        ]
        .into_iter()
        .for_each(|(namespaces, object_prefix, expected_prefix)| {
            with_startup_constructor(
                |request, _| {
                    assert!(request.is_list_objects());
                    Answer::new(
                        200,
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                    )
                },
                |mut config, loader, requests| async move {
                    config.namespace_prefixes = namespaces;
                    config.object_prefix = object_prefix.to_string();
                    config.initial_agent_files_bucket = "initial-files-only".to_string();
                    config.oplog_payload_bucket = "payload-objects-only".to_string();
                    ConfiguredS3BlobStorageFactory { loader }
                        .create(config, &[namespace])
                        .await
                        .unwrap();
                    let requests = sent(&requests);
                    assert_eq!(requests.len(), 1);
                    assert_startup_request(&requests[0], bucket, expected_prefix);
                },
            );
        });
    });
}

#[test]
fn startup_access_check_accepts_a_service_refusal() {
    with_startup_constructor(
        |_, _| Answer::new(403, "<Error><Code>AccessDenied</Code></Error>"),
        |config, loader, requests| async move {
            construction_access_contract(ConfiguredS3BlobStorageFactory { loader }, config).await;
            let requests = sent(&requests);
            assert_eq!(requests.len(), 1);
            assert_startup_request(
                &requests[0],
                "startup-probe-only",
                "objects-not-the-startup-bucket/",
            );
        },
    );
}

#[test]
fn startup_access_check_retains_a_transport_failure() {
    with_startup_constructor(
        |_, _| {
            Answer::transport_error(ConnectorError::io(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "selected bucket transport refusal",
            ))))
        },
        |mut config, loader, requests| async move {
            config.retries.max_attempts = 3;
            config.retries.max_jitter_factor = None;
            let error =
                construction_refusal_contract(ConfiguredS3BlobStorageFactory { loader }, config)
                    .await;
            let sdk_error = error
                .downcast_ref::<SdkError<ListObjectsV2Error>>()
                .expect("the original list error must remain in the chain");
            assert!(matches!(sdk_error, SdkError::DispatchFailure(_)));
            let cause = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                .expect("the original transport cause must remain in the chain");
            assert_eq!(cause.kind(), std::io::ErrorKind::ConnectionRefused);
            assert_eq!(cause.to_string(), "selected bucket transport refusal");
            assert!(error.to_string().contains("startup-probe-only"));
            let requests = sent(&requests);
            assert_eq!(requests.len(), 3);
            assert_startup_request(
                &requests[0],
                "startup-probe-only",
                "objects-not-the-startup-bucket/",
            );
        },
    );
}

async fn construction_refusal_contract(
    factory: impl S3BlobStorageFactory,
    config: S3BlobStorageConfig,
) -> anyhow::Error {
    let bucket = config.compilation_cache_bucket.clone();
    let error = factory
        .create(config, &[S3StartupNamespace::CompilationCache])
        .await
        .expect_err("a construction failure must not return storage");
    assert_eq!(
        error.to_string(),
        format!("S3 startup check failed for bucket {bucket}")
    );
    assert!(matches!(
        error.downcast_ref::<SdkError<ListObjectsV2Error>>(),
        Some(SdkError::DispatchFailure(_))
    ));
    let cause = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .expect("the typed construction cause must remain in the chain");
    assert_eq!(cause.kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!(cause.to_string(), "selected bucket transport refusal");
    error
}

#[test]
fn in_memory_construction_retains_the_startup_error() {
    figment::Jail::expect_with(|jail| {
        let mut config = constructor_config(jail);
        config.aws_endpoint_url = Some("http://s3.test".to_string());
        let failure: SdkError<ListObjectsV2Error> =
            SdkError::dispatch_failure(ConnectorError::io(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "selected bucket transport refusal",
            ))));
        let factory = InMemoryS3BlobStorageFactory::failed(failure);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(construction_refusal_contract(factory, config));
        Ok(())
    });
}

async fn construction_access_contract(
    factory: impl S3BlobStorageFactory,
    config: S3BlobStorageConfig,
) {
    factory
        .create(config, &[S3StartupNamespace::CompilationCache])
        .await
        .expect("a received response must return storage");
}

async fn construction_success_contract(
    factory: impl S3BlobStorageFactory,
    config: S3BlobStorageConfig,
) {
    let storage = factory
        .create(config, &[S3StartupNamespace::CompilationCache])
        .await
        .unwrap();
    let value = storage
        .get_raw(
            "construction-contract",
            "read",
            BlobStorageNamespace::ComponentUploads {
                account_id: AccountId::SYSTEM,
            },
            Path::new("after-startup"),
        )
        .await
        .unwrap();
    assert_eq!(value.as_deref(), Some(b"factory bytes".as_slice()));
}

#[test]
fn construction_returns_usable_storage() {
    with_startup_constructor(
        |request, _| {
            let uri = url::Url::parse(&request.uri).unwrap();
            match uri.path() {
                "/component-objects-only/objects-not-the-startup-bucket/component_uploads/00000000-0000-0000-0000-000000000000/after-startup" => {
                    Answer::new(200, "factory bytes")
                }
                "/startup-probe-only/" => Answer::new(
                    200,
                    "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                ),
                other => panic!("unexpected request path {other}"),
            }
        },
        |config, loader, requests| async move {
            construction_success_contract(ConfiguredS3BlobStorageFactory { loader }, config).await;
            let requests = sent(&requests);
            assert_eq!(requests.len(), 2);
            assert_startup_request(
                &requests[0],
                "startup-probe-only",
                "objects-not-the-startup-bucket/",
            );
            assert_eq!(requests[0].authorization, None);
            assert_eq!(requests[1].method, "GET");
            assert!(requests[1].authorization.as_deref().is_some_and(|value| {
                value.starts_with("AWS4-HMAC-SHA256 Credential=constructor-fixture/")
                    && value.contains("/us-east-1/s3/aws4_request")
            }));
        },
    );
}

#[test]
fn in_memory_construction_returns_usable_storage() {
    figment::Jail::expect_with(|jail| {
        let mut config = constructor_config(jail);
        config.aws_endpoint_url = Some("http://s3.test".to_string());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let storage = Arc::new(InMemoryBlobStorage::new());
                storage
                    .put_raw(
                        "construction-contract",
                        "seed",
                        BlobStorageNamespace::ComponentUploads {
                            account_id: AccountId::SYSTEM,
                        },
                        Path::new("after-startup"),
                        b"factory bytes",
                    )
                    .await
                    .unwrap();
                let factory = InMemoryS3BlobStorageFactory::ready(storage);
                construction_success_contract(factory, config).await;
            });
        Ok(())
    });
}

#[test]
fn startup_checks_each_required_bucket_authority() {
    [false, true].into_iter().for_each(|second_reachable| {
        with_startup_constructor(
            move |request, _| {
                let uri = url::Url::parse(&request.uri).unwrap();
                match uri.host_str().unwrap() {
                    "component-objects-only.s3.test" => Answer::new(403, ""),
                    "initial-files-only.s3.test" if second_reachable => Answer::new(404, ""),
                    "initial-files-only.s3.test" => {
                        Answer::transport_error(ConnectorError::io(Box::new(std::io::Error::new(
                            std::io::ErrorKind::ConnectionRefused,
                            "second bucket unreachable",
                        ))))
                    }
                    other => panic!("unexpected bucket authority: {other}"),
                }
            },
            |mut config, loader, requests| async move {
                config.aws_path_style = Some(false);
                config.initial_agent_files_bucket = "initial-files-only".into();
                config.retries.max_attempts = 1;
                let result = ConfiguredS3BlobStorageFactory { loader }
                    .create(
                        config,
                        &[
                            S3StartupNamespace::Components,
                            S3StartupNamespace::InitialAgentFiles,
                            S3StartupNamespace::Components,
                        ],
                    )
                    .await;
                if second_reachable {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert!(error.to_string().contains("initial-files-only"));
                    assert_eq!(error.root_cause().to_string(), "second bucket unreachable");
                }
                assert_eq!(sent(&requests).len(), 2);
            },
        );
    });
}

#[test]
fn construction_prepared_failures_survive_scope_changes() {
    [
        ("objects-not-the-startup-bucket", "startup-probe-only"),
        ("changed-prefix", "startup-probe-only"),
        ("changed-prefix", "changed-bucket"),
    ]
    .into_iter()
    .for_each(|(prefix, bucket)| {
        with_startup_constructor(
            move |_, _| {
                Answer::transport_error(ConnectorError::io(Box::new(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "selected bucket transport refusal",
                ))))
            },
            |mut config, loader, requests| async move {
                config.object_prefix = prefix.to_string();
                config.compilation_cache_bucket = bucket.to_string();
                config.retries.max_attempts = 1;
                let real = ConfiguredS3BlobStorageFactory { loader };
                let double = InMemoryS3BlobStorageFactory::failed(
                    SdkError::<ListObjectsV2Error>::dispatch_failure(ConnectorError::io(Box::new(
                        std::io::Error::new(
                            std::io::ErrorKind::ConnectionRefused,
                            "selected bucket transport refusal",
                        ),
                    ))),
                );
                construction_refusal_contract(real, config.clone()).await;
                construction_refusal_contract(double, config).await;
                assert_eq!(sent(&requests).len(), 1);
            },
        );
    });
}

async fn construction_validation_contract(
    factory: impl S3BlobStorageFactory,
    mut config: S3BlobStorageConfig,
) {
    config.namespace_prefixes = false;
    config.compilation_cache_bucket = "duplicate-constructor-bucket".to_string();
    config.custom_data_bucket = "duplicate-constructor-bucket".to_string();
    let error = factory
        .create(config, &[S3StartupNamespace::CompilationCache])
        .await
        .expect_err("invalid configuration must precede the construction result");
    assert_eq!(
        error.to_string(),
        "blob_storage.config.compilation_cache_bucket and blob_storage.config.custom_data_bucket both name the bucket \"duplicate-constructor-bucket\": give each of them its own bucket, or enable blob_storage.config.namespace_prefixes"
    );
}

#[test]
fn construction_validates_before_accessing_the_bucket() {
    with_startup_constructor(
        |_, _| panic!("invalid configuration must fail before contacting S3"),
        |config, loader, requests| async move {
            construction_validation_contract(ConfiguredS3BlobStorageFactory { loader }, config)
                .await;
            assert!(sent(&requests).is_empty());
        },
    );
}

#[test]
fn in_memory_construction_validates_before_returning_its_result() {
    figment::Jail::expect_with(|jail| {
        let config = constructor_config(jail);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let ready =
                    InMemoryS3BlobStorageFactory::ready(Arc::new(InMemoryBlobStorage::new()));
                construction_validation_contract(ready, config.clone()).await;
                let failed = InMemoryS3BlobStorageFactory::failed(
                    SdkError::<ListObjectsV2Error>::construction_failure(std::io::Error::other(
                        "prepared failure must not hide invalid configuration",
                    )),
                );
                construction_validation_contract(failed, config).await;
            });
        Ok(())
    });
}

#[test]
fn startup_access_check_times_out_at_ten_seconds() {
    let arrived = Arc::new(tokio::sync::Notify::new());
    let notify = arrived.clone();
    with_startup_constructor(
        move |_, _| {
            notify.notify_one();
            Answer::pending()
        },
        |config, loader, requests| async move {
            let started = tokio::time::Instant::now();
            let check = S3BlobStorage::with_config_loader(
                config.clone(),
                &[S3StartupNamespace::CompilationCache],
                loader,
            );
            tokio::pin!(check);

            tokio::select! {
                result = &mut check => panic!("check finished before request arrival: {result:?}"),
                _ = arrived.notified() => {}
            }
            let recorded = sent(&requests);
            assert_eq!(recorded.len(), 1);
            assert_startup_request(
                &recorded[0],
                "startup-probe-only",
                "objects-not-the-startup-bucket/",
            );

            tokio::select! {
                result = &mut check => panic!("check finished before ten seconds: {result:?}"),
                _ = tokio::time::advance(Duration::from_secs(9)) => {}
            }
            assert!(futures::poll!(check.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            let error = check.await.unwrap_err();

            assert_eq!(started.elapsed(), Duration::from_secs(10));
            error
                .downcast_ref::<tokio::time::error::Elapsed>()
                .expect("the access-check deadline must retain the Tokio cause");
            assert!(error.to_string().contains("startup-probe-only"));
            assert_eq!(sent(&requests).len(), 1);
            let prepared = InMemoryS3BlobStorageFactory::failed(error)
                .create(config, &[S3StartupNamespace::CompilationCache])
                .await
                .unwrap_err();
            assert!(
                prepared
                    .downcast_ref::<tokio::time::error::Elapsed>()
                    .is_some()
            );
            assert!(prepared.to_string().contains("startup-probe-only"));
        },
    );
}

/// Gives the path of the URI of each request, without the endpoint and the query. The path style
/// of the client puts the bucket first in the path.
fn request_paths(requests: &SentRequests) -> Vec<String> {
    sent(requests)
        .iter()
        .map(|request| {
            request
                .uri
                .strip_prefix("http://s3.test")
                .unwrap_or(&request.uri)
                .split('?')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// Gives the `BlobRangeError` of an error of the blob storage, or `None` for another error.
fn range_error(error: anyhow::Error) -> Option<BlobRangeError> {
    error.downcast_ref::<BlobRangeError>().copied()
}

/// Gives the `BodyLengthError` of an error of the blob storage, or `None` for another error.
fn length_error(error: anyhow::Error) -> Option<BodyLengthError> {
    error.downcast_ref::<BodyLengthError>().copied()
}

/// Gives the chunks as a stream of chunks without an error.
fn chunks(parts: &[&'static str]) -> impl Stream<Item = Result<Bytes, anyhow::Error>> + use<> {
    futures::stream::iter(
        parts
            .iter()
            .map(|part| Ok(Bytes::from_static(part.as_bytes())))
            .collect::<Vec<_>>(),
    )
}

/// Gives a text of `length` bytes, the letters from `a` to `z` again and again.
fn letters(length: usize) -> String {
    ('a'..='z').cycle().take(length).collect()
}

/// Gives the `BlobNameError` of an error of the blob storage, or `None` for another error.
fn name_error(error: anyhow::Error) -> Option<BlobNameError> {
    error.downcast_ref::<BlobNameError>().cloned()
}

/// Gives the `BlobMissingError` of an error of the blob storage, or `None` for another error.
///
/// `blob_store_error` in `golem_worker_executor::services::blob_store` downcasts the same way,
/// and makes a `BlobStoreError::NotFound`, which is permanent, of what it gets.
fn missing_error(error: anyhow::Error) -> Option<BlobMissingError> {
    error.downcast_ref::<BlobMissingError>().cloned()
}

/// The lines that a subscriber wrote, one JSON object for each event.
#[derive(Clone, Default)]
struct LogLines(Arc<Mutex<Vec<u8>>>);

impl LogLines {
    /// Gives the `op_label` of each event of the retry loop of `golem_service_support::retries`, in the
    /// order of the events.
    fn retry_ops(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["target"] == "golem_service_support::retries")
            .map(|event| {
                event["fields"]["op_label"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }
}

impl std::io::Write for LogLines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogLines {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A subscriber that records no event, and that is interested in each callsite.
///
/// `open_each_callsite` makes it the default subscriber of the process.
struct OpenCallsites;

impl tracing::Subscriber for OpenCallsites {
    fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, _event: &Event<'_>) {}

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

/// Makes `OpenCallsites` the default subscriber of the process, one time.
///
/// `tracing` keeps one `Interest` for each callsite, for the full process, and the first event
/// of a callsite makes that `Interest` from the subscriber of the thread that gives the event.
/// A thread with no subscriber makes `Interest::never`, and then `tracing` keeps each later
/// event of that callsite away from every subscriber, also from the subscriber that
/// `with_error_log` attaches to its own future. The tests share one process and more than one
/// thread, so the thread that first gives an event of the retry loop is not always the thread
/// of the test that reads the error log. A service sets its default subscriber before its
/// first request, and gets the `Interest` of each callsite from that subscriber.
///
/// `OpenCallsites` is interested in each callsite, so each callsite gets `Interest::sometimes`,
/// `tracing` asks the subscriber of the thread about each event, and the subscriber of
/// `with_error_log` gets each error that its future gives. `OpenCallsites` records no event, so
/// a test that attaches no subscriber gets no output.
fn open_each_callsite() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(OpenCallsites)
            .expect("the tests set no other default subscriber of the process");
    });
}

/// Runs a future with a subscriber that records each event of the `error` level, and no event
/// of a lower level.
///
/// Gives the output of the future, and the `op_label` of each recorded event of the retry loop,
/// in the order of the events.
async fn with_error_log<T>(future: impl Future<Output = T>) -> (T, Vec<String>) {
    open_each_callsite();
    let lines = LogLines::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(Level::ERROR)
        .with_writer(lines.clone())
        .finish();
    let output = future.with_subscriber(subscriber).await;
    (output, lines.retry_ops())
}

/// Gives the number of failures that the metric `golem_external_call_failure_total` counts for the
/// given operation, on every target.
///
/// The counter is cumulative over the process, so a test reads it before and after the
/// operation and uses the difference.
fn external_call_failures(op_label: &str) -> f64 {
    prometheus::gather()
        .iter()
        .filter(|family| family.name() == "golem_external_call_failure_total")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            metric
                .get_label()
                .iter()
                .any(|label| (label.name(), label.value()) == ("op", op_label))
        })
        .map(|metric| metric.get_counter().value())
        .sum()
}

fn namespace() -> BlobStorageNamespace {
    BlobStorageNamespace::CustomStorage {
        environment_id: EnvironmentId(Uuid::nil()),
    }
}

/// Gives the key prefix of `namespace()` in a storage without an object prefix.
fn namespace_prefix() -> String {
    Uuid::nil().to_string()
}

fn bulk_keys(prefix: &str) -> Vec<String> {
    (0..2001)
        .map(|index| format!("{prefix}bulk/{index:04}"))
        .collect()
}

fn listed_blob(path: &str, size: u64) -> ListedBlob {
    ListedBlob {
        path: Path::new(path).into(),
        size,
    }
}

const EMPTY_DELETE_RESULT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"></DeleteResult>"#;

const INVALID_RANGE: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>InvalidRange</Code><Message>The requested range is not satisfiable</Message></Error>"#;

/// The body of the error of a fault of the server itself. S3 gives the code `InternalError`
/// with the status 500, and the `PutObject` classifier of the SDK adds the code to
/// `TRANSIENT_ERRORS`, so a 4xx that carries the code asks for one more attempt as well.
const INTERNAL_ERROR: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>InternalError</Code><Message>We encountered an internal error</Message></Error>"#;

const NO_SUCH_KEY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>"#;

/// The body of the error of a bucket that is not there. S3 and MinIO give the code
/// `NoSuchBucket` with the status 404, as they give `NoSuchKey` with the status 404, so the
/// code is the one part of the error that a missing bucket and a missing source key do not
/// share.
const NO_SUCH_BUCKET: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist.</Message></Error>"#;

/// The body of the error of a request that the credentials of the client cannot do. S3 and MinIO
/// give the code `AccessDenied` with the status 403.
const ACCESS_DENIED: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>"#;

/// The body of the response of a `CopyObject` that S3 did.
const COPY_RESULT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><CopyObjectResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LastModified>2015-10-21T07:28:00.000Z</LastModified><ETag>"9b2cf535f27731c974343645a3985328"</ETag></CopyObjectResult>"#;

/// The body of the error of a body that is over the 5 GiB that one `PutObject` accepts. S3 and
/// MinIO give the code `EntityTooLarge` with the status 400 (`ErrEntityTooLarge` in
/// `cmd/api-errors.go`). The S3 model names no error of `PutObject` for this code, so the SDK
/// gives it as `PutObjectError::Unhandled` and keeps the code in the metadata of the error.
const ENTITY_TOO_LARGE: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>EntityTooLarge</Code><Message>Your proposed upload exceeds the maximum allowed object size.</Message></Error>"#;

/// The body of the error of a request that S3 asks the client to send again. S3 gives the code
/// `RequestTimeout` with the status 400, and `TRANSIENT_ERRORS` in
/// `aws_runtime::retries::classifiers` holds the code, so the status alone must not make a
/// permanent error of it.
const REQUEST_TIMEOUT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>RequestTimeout</Code><Message>Your socket connection to the server was not read from or written to within the timeout period.</Message></Error>"#;

/// The body of the answer of a server that asks the client to send fewer requests. S3 and
/// MinIO give the code `SlowDown` with the status 503.
const SLOW_DOWN: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>SlowDown</Code><Message>Please reduce your request rate.</Message></Error>"#;

/// The body of another answer of a server that asks the client to send fewer requests.
/// `THROTTLING_ERRORS` in `aws_runtime::retries::classifiers` holds `ThrottlingException`, and
/// the classifier of the SDK reads the code and not the status of the response, so a 4xx that
/// carries the code asks for one more attempt.
const THROTTLING_EXCEPTION: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>ThrottlingException</Code><Message>Rate exceeded.</Message></Error>"#;

/// The body of the error of a conditional write to a key that already has an object. S3 gives
/// the code `PreconditionFailed` with the status 412 for a `PutObject` with `If-None-Match: *`,
/// and so does MinIO (`ErrPreconditionFailed` in `cmd/api-errors.go`).
const PRECONDITION_FAILED: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>PreconditionFailed</Code><Message>At least one of the pre-conditions you specified did not hold</Message><Condition>If-None-Match</Condition></Error>"#;

/// The body of the error of a conditional write that met a request on the same key. S3 gives
/// the code `ConditionalRequestConflict` with the status 409, and its documentation of
/// conditional writes says that a `PutObject` can go again after it.
const CONDITIONAL_REQUEST_CONFLICT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>ConditionalRequestConflict</Code><Message>A conflicting conditional operation is currently in progress against this resource.</Message></Error>"#;

/// The body of the error of a request that is not valid. The S3 model names `InvalidRequest` as
/// an error of `PutObject`, so the SDK gives the `PutObjectError::InvalidRequest` variant for
/// the code, whatever status the response carries.
const INVALID_REQUEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>InvalidRequest</Code><Message>A parameter or header in your request is not valid.</Message></Error>"#;

fn delete_result_with_error(key: &str, code: &str, message: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Error><Key>{key}</Key><Code>{code}</Code><Message>{message}</Message></Error></DeleteResult>"#
    )
}

/// Makes a listing page whose one `Contents` element has no `Size`.
fn list_page_without_size(key: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>bucket</Name><IsTruncated>false</IsTruncated><Contents><Key>{key}</Key></Contents></ListBucketResult>"#
    )
}

fn list_page(objects: &[(String, u64)], next_token: Option<&str>) -> String {
    let contents = objects
        .iter()
        .map(|(key, size)| format!("<Contents><Key>{key}</Key><Size>{size}</Size></Contents>"))
        .collect::<String>();
    let truncation = next_token.map_or_else(
        || "<IsTruncated>false</IsTruncated>".to_string(),
        |token| {
            format!(
                "<IsTruncated>true</IsTruncated><NextContinuationToken>{token}</NextContinuationToken>"
            )
        },
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>bucket</Name>{truncation}{contents}</ListBucketResult>"#
    )
}

#[test]
async fn delete_many_sends_at_most_1000_keys_in_each_request() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, EMPTY_DELETE_RESULT));
    let paths = bulk_keys("")
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();

    storage
        .delete_many("test", "delete-many", namespace(), &paths)
        .await
        .unwrap();

    let requests = sent(&requests);
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request.is_delete_objects(),
                request.body.contains("<Quiet>true</Quiet>"),
                request.deleted_keys().len()
            ))
            .collect::<Vec<_>>(),
        vec![(true, true, 1000), (true, true, 1000), (true, true, 1)]
    );
    assert_eq!(
        requests
            .iter()
            .flat_map(SentRequest::deleted_keys)
            .collect::<Vec<_>>(),
        bulk_keys(&format!("{}/", namespace_prefix()))
    );
}

#[test]
async fn delete_dir_sends_at_most_1000_keys_in_each_request() {
    let keys = bulk_keys(&format!("{}/", namespace_prefix()));
    let listing = list_page(
        &keys.iter().map(|key| (key.clone(), 4)).collect::<Vec<_>>(),
        None,
    );
    let listed_bytes = 4 * keys.len() as u64;
    let (storage, requests) = scripted_storage("", move |request, _| {
        if request.is_list_objects() {
            Answer::new(200, listing.clone())
        } else {
            Answer::new(200, EMPTY_DELETE_RESULT)
        }
    });

    let deleted = storage
        .delete_dir("test", "delete-dir", namespace(), Path::new("bulk"))
        .await
        .unwrap();

    let requests = sent(&requests);
    assert_eq!(
        (
            deleted,
            requests
                .iter()
                .map(|request| (request.is_list_objects(), request.deleted_keys().len()))
                .collect::<Vec<_>>()
        ),
        (
            Some(listed_bytes),
            vec![(true, 0), (false, 1000), (false, 1000), (false, 1)]
        )
    );
    assert_eq!(
        requests
            .iter()
            .flat_map(SentRequest::deleted_keys)
            .collect::<Vec<_>>(),
        keys
    );
}

#[test]
async fn delete_many_with_no_paths_sends_no_request() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, EMPTY_DELETE_RESULT));

    storage
        .delete_many("test", "delete-many", namespace(), &[])
        .await
        .unwrap();

    assert_eq!(sent(&requests).len(), 0);
}

#[test]
async fn delete_many_fails_when_s3_reports_a_key_error() {
    let key = format!("{}/bulk/0001", namespace_prefix());
    let answered_key = key.clone();
    let (storage, requests) = scripted_storage("", move |_, _| {
        Answer::new(
            200,
            delete_result_with_error(&answered_key, "AccessDenied", "Access Denied"),
        )
    });

    let error = storage
        .delete_many(
            "test",
            "delete-many",
            namespace(),
            &[PathBuf::from("bulk/0001"), PathBuf::from("bulk/0002")],
        )
        .await
        .unwrap_err();

    assert_eq!(
        (sent(&requests).len(), error.to_string()),
        (
            1,
            format!(
                "S3 did not delete 1 of 2 keys in bucket {}; key error: {key}: AccessDenied: Access Denied",
                storage.config.custom_data_bucket
            )
        )
    );
}

#[test]
async fn delete_many_retries_only_the_transiently_failed_key() {
    let first_key = format!("{}/bulk/0001", namespace_prefix());
    let failed_key = format!("{}/bulk/0002", namespace_prefix());
    let answered_key = failed_key.clone();
    let (storage, requests) = scripted_storage("", move |_, earlier| match earlier {
        0 => Answer::new(
            200,
            delete_result_with_error(&answered_key, "InternalError", "Internal error"),
        ),
        1 => Answer::transport_error(ConnectorError::io("connection reset".into())),
        _ => Answer::new(200, EMPTY_DELETE_RESULT),
    });

    storage
        .delete_many(
            "test",
            "delete-many",
            namespace(),
            &[PathBuf::from("bulk/0001"), PathBuf::from("bulk/0002")],
        )
        .await
        .unwrap();

    assert_eq!(
        sent(&requests)
            .iter()
            .map(SentRequest::deleted_keys)
            .collect::<Vec<_>>(),
        vec![
            vec![first_key, failed_key.clone()],
            vec![failed_key.clone()],
            vec![failed_key],
        ]
    );
}

#[test]
async fn delete_many_stops_on_a_permanent_error_in_a_mixed_response() {
    let transient_key = format!("{}/bulk/0001", namespace_prefix());
    let permanent_key = format!("{}/bulk/0002", namespace_prefix());
    let body = format!(
        r#"<DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Error><Key>{transient_key}</Key><Code>SlowDown</Code></Error><Error><Key>{permanent_key}</Key><Code>AccessDenied</Code></Error></DeleteResult>"#
    );
    let (storage, requests) = scripted_storage("", move |_, _| Answer::new(200, body.clone()));

    let error = storage
        .delete_many(
            "test",
            "delete-many",
            namespace(),
            &[PathBuf::from("bulk/0001"), PathBuf::from("bulk/0002")],
        )
        .await
        .unwrap_err();

    assert_eq!(sent(&requests).len(), 1);
    assert!(
        error
            .to_string()
            .contains(&format!("{permanent_key}: AccessDenied"))
    );
}

#[test]
async fn get_raw_slice_refuses_an_inverted_range_without_a_request() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, "abcdef"));

    let result = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            3,
            2,
        )
        .await;

    assert_eq!(
        (result.map_err(range_error), sent(&requests).len()),
        (Err(Some(BlobRangeError { start: 3, end: 2 })), 0)
    );
}

#[test]
async fn get_raw_slice_refuses_an_inverted_range_before_it_checks_the_path() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, "abcdef"));

    let result = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("../x"),
            3,
            2,
        )
        .await;

    assert_eq!(
        (result.map_err(range_error), sent(&requests).len()),
        (Err(Some(BlobRangeError { start: 3, end: 2 })), 0)
    );
}

#[test]
async fn get_raw_slice_turns_416_into_a_range_error_without_a_retry() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(416, INVALID_RANGE));

    let result = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            6,
            9,
        )
        .await;

    assert_eq!(
        (
            result.map_err(range_error),
            sent(&requests)
                .iter()
                .map(|request| request.range.clone())
                .collect::<Vec<_>>()
        ),
        (
            Err(Some(BlobRangeError { start: 6, end: 9 })),
            vec![Some("bytes=6-9".to_string())]
        )
    );
}

/// A guest gives a negative offset as the `u64` value that it wraps to. No offset of the `Range`
/// header is larger than 5 TiB, the size of the largest S3 object, so every server parses the
/// header. Such a range is outside every object, and the answer of S3 gives the range error of
/// the range that the guest gave.
#[test]
async fn get_raw_slice_sends_no_offset_past_the_largest_object() {
    let (storage, requests) = scripted_storage("", |request, _| match request.range.as_deref() {
        Some("bytes=3-5497558138880") => Answer::partial(Some("bytes 3-5/6"), "def"),
        _ => Answer::new(416, INVALID_RANGE),
    });
    let read = |start, end| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            start,
            end,
        )
    };

    let wrapped_start = read(u64::MAX, u64::MAX).await.map_err(range_error);
    let wrapped_end = read(3, u64::MAX).await.map_err(range_error);

    assert_eq!(
        (
            wrapped_start,
            wrapped_end,
            sent(&requests)
                .iter()
                .map(|request| request.range.clone())
                .collect::<Vec<_>>()
        ),
        (
            Err(Some(BlobRangeError {
                start: u64::MAX,
                end: u64::MAX
            })),
            Err(Some(BlobRangeError {
                start: 3,
                end: u64::MAX
            })),
            vec![
                Some("bytes=5497558138880-5497558138880".to_string()),
                Some("bytes=3-5497558138880".to_string())
            ]
        )
    );
}

#[test]
async fn get_raw_slice_keeps_a_416_and_a_missing_object_out_of_the_error_log() {
    // The 416 and the missing key are not retriable, so each of those reads makes 1 attempt.
    // The read that gets a server error is the control. The blob storage makes 3 attempts for
    // it: the first 2 record a warning, which is not in the error log, and the last records an
    // error and counts a failure.
    let (storage, requests) = scripted_storage("", |request, _| {
        if request.uri.contains("outside") {
            Answer::new(416, INVALID_RANGE)
        } else if request.uri.contains("missing") {
            Answer::new(404, NO_SUCH_KEY)
        } else {
            Answer::new(500, INTERNAL_ERROR)
        }
    });
    let ops = [
        "get-raw-slice-416",
        "get-raw-slice-404",
        "get-raw-slice-500",
    ];
    let read = |path: &'static str, op_label: &'static str| {
        storage.get_raw_slice("test", op_label, namespace(), Path::new(path), 6, 9)
    };
    let failures_before = ops.map(external_call_failures);

    let ((outside, missing, failing), errors) = with_error_log(async {
        (
            read("outside", ops[0]).await.map_err(range_error),
            read("missing", ops[1]).await.map_err(range_error),
            read("failing", ops[2]).await.map_err(range_error),
        )
    })
    .await;
    let failures = ops
        .map(external_call_failures)
        .iter()
        .zip(failures_before)
        .map(|(after, before)| after - before)
        .collect::<Vec<_>>();

    assert_eq!(
        (
            outside,
            missing,
            failing,
            errors,
            failures,
            sent(&requests).len()
        ),
        (
            Err(Some(BlobRangeError { start: 6, end: 9 })),
            Ok(None),
            Err(None),
            vec![ops[2].to_string()],
            vec![0.0, 0.0, 1.0],
            5
        )
    );
}

#[test]
async fn get_raw_slice_takes_the_range_out_of_a_200_response() {
    // The script gives 200 with the full object, no content range and no content length. The
    // backend uses the body as the full object, which is what RFC 9110 lets a server that
    // ignores the range send (sections 14.2 and 15.5.17). The last range is the one that a
    // guest reaches the host with after it gives a negative offset for the start and the end.
    // The S3 case of `get_raw_slice_uses_inclusive_ranges` in
    // `golem-worker-service/tests/blob_storage.rs` reads the same ranges from RustFS.
    let (storage, requests) = scripted_storage("", |request, _| {
        if request.uri.contains("empty") {
            Answer::new(200, "")
        } else {
            Answer::new(200, "abcdef")
        }
    });
    let read = |path: &'static str, start: u64, end: u64| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new(path),
            start,
            end,
        )
    };

    let inside = read("blob", 1, 3).await.unwrap();
    let last_byte = read("blob", 5, 5).await.unwrap();
    let whole = read("blob", 0, 5).await.unwrap();
    let outside = [
        ("blob", 0, 6),
        ("blob", 6, 6),
        ("empty", 0, 0),
        ("blob", u64::MAX, u64::MAX),
    ];
    let range_errors = futures::stream::iter(outside)
        .then(|(path, start, end)| async move { read(path, start, end).await.map_err(range_error) })
        .collect::<Vec<_>>()
        .await;

    assert_eq!(
        (
            inside,
            last_byte,
            whole,
            range_errors,
            sent(&requests).len()
        ),
        (
            Some(b"bcd".to_vec()),
            Some(b"f".to_vec()),
            Some(b"abcdef".to_vec()),
            outside
                .map(|(_, start, end)| Err(Some(BlobRangeError { start, end })))
                .to_vec(),
            7
        )
    );
}

#[test]
async fn get_raw_slice_refuses_a_range_past_the_content_length_without_reading_the_body() {
    // The script gives 200 with the full object and its content length, and counts the
    // bodies that get read.
    let body_reads = Arc::new(AtomicUsize::new(0));
    let (storage, requests) = scripted_storage("", {
        let body_reads = body_reads.clone();
        move |_, _| Answer::whole_object("abcdef", &body_reads)
    });
    let read = |start, end| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            start,
            end,
        )
    };

    let outside = [(0, 6), (6, 6), (7, u64::MAX)];
    let range_errors = futures::stream::iter(outside)
        .then(|(start, end)| async move { read(start, end).await.map_err(range_error) })
        .collect::<Vec<_>>()
        .await;
    let bodies_read_outside = body_reads.load(Ordering::SeqCst);
    let inside = read(1, 3).await.unwrap();

    assert_eq!(
        (
            range_errors,
            bodies_read_outside,
            inside,
            body_reads.load(Ordering::SeqCst),
            sent(&requests).len()
        ),
        (
            outside
                .map(|(start, end)| Err(Some(BlobRangeError { start, end })))
                .to_vec(),
            0,
            Some(b"bcd".to_vec()),
            1,
            4
        )
    );
}

#[test]
async fn get_raw_slice_reads_the_status_of_the_attempt_that_gave_the_output() {
    // The SDK makes 2 attempts for the one request of the blob storage. The first gets a
    // server error, and the second gets the full object with the status 200.
    let (storage, requests) = scripted_storage_with(
        RetryConfig::standard()
            .with_max_attempts(2)
            .with_initial_backoff(Duration::from_millis(1)),
        1,
        "",
        |_, earlier| {
            if earlier == 0 {
                Answer::new(500, INTERNAL_ERROR)
            } else {
                Answer::new(200, "abcdef")
            }
        },
    );

    let result = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            1,
            3,
        )
        .await
        .unwrap();

    assert_eq!((result, sent(&requests).len()), (Some(b"bcd".to_vec()), 2));
}

#[test]
async fn get_raw_slice_checks_the_range_that_s3_returns() {
    let (storage, _) = scripted_storage("", |request, _| match request.range.as_deref() {
        Some("bytes=1-3") => Answer::partial(Some("bytes 1-3/6"), "bcd"),
        Some("bytes=5-5") => Answer::partial(Some("bytes 5-5/6"), "f"),
        Some("bytes=4-9") => Answer::partial(Some("bytes 4-5/6"), "ef"),
        Some("bytes=2-4") => Answer::partial(Some("bytes 0-3/6"), "abcd"),
        Some("bytes=1-4") => Answer::partial(Some("bytes 1-5/6"), "bcde"),
        Some("bytes=0-1") => Answer::partial(Some("bytes 0-3/6"), "abcd"),
        Some("bytes=0-2") => Answer::partial(Some("bytes 0-2/6"), "a"),
        Some("bytes=3-4") => Answer::partial(Some("bytes 3-4/6"), "def"),
        Some("bytes=3-5") => Answer::partial(Some("bytes 1-5/6"), "def"),
        Some("bytes=0-5497558138880") => {
            Answer::partial(Some("bytes 0-18446744073709551615/*"), "a")
        }
        _ => Answer {
            content_length: Some(6),
            ..Answer::partial(None, "abcdef")
        },
    });
    let read = |start, end| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            start,
            end,
        )
    };
    let read_error = |start, end| async move { read(start, end).await.map_err(range_error) };

    let inside = read(1, 3).await.unwrap();
    let one_byte = read(5, 5).await.unwrap();
    let after_the_end = read_error(4, 9).await;
    let from_another_byte = read_error(2, 4).await;
    // The content range starts before the range, and the body has the bytes of the range.
    let starting_before_the_range = read_error(3, 5).await;
    // The content range ends after the range, and the body has the bytes of the range.
    let ending_after_the_range = read_error(1, 4).await;
    // The content range ends after the range, and the body has the bytes of the content range.
    let more_than_the_range = read_error(0, 1).await;
    let short_body = read_error(0, 2).await;
    let long_body = read_error(3, 4).await;
    let without_content_range = read_error(0, 5).await;
    // The backend does not use the body of a 206 response without a content range as the full
    // object, so its content length does not tell the backend whether the range is in the
    // object.
    let partial_without_content_range = read_error(0, 9).await;
    // The range from 0 to `u64::MAX` has more bytes than a `u64` counts. The content range gives
    // the same range, so no byte of the range is missing from it, and the error is not a
    // `BlobRangeError`.
    let every_offset = read_error(0, u64::MAX).await;

    assert_eq!(
        (
            inside,
            one_byte,
            after_the_end,
            from_another_byte,
            starting_before_the_range,
            ending_after_the_range,
            more_than_the_range,
            short_body,
            long_body,
            without_content_range,
            partial_without_content_range,
            every_offset
        ),
        (
            Some(b"bcd".to_vec()),
            Some(b"f".to_vec()),
            Err(Some(BlobRangeError { start: 4, end: 9 })),
            Err(None),
            Err(None),
            Err(None),
            Err(None),
            Err(None),
            Err(None),
            Err(None),
            Err(None),
            Err(None)
        )
    );
}

#[test]
async fn read_body_reads_the_chunks_into_one_buffer_of_the_expected_length() {
    let with_length = read_body(chunks(&["abc", "de", "f"]), Some(6))
        .await
        .unwrap();
    let without_length = read_body(chunks(&["abc", "de", "f"]), None).await.unwrap();
    let empty = read_body(chunks(&[]), Some(0)).await.unwrap();

    assert_eq!(
        (
            with_length.capacity(),
            with_length,
            without_length,
            empty.capacity(),
            empty
        ),
        (6, b"abcdef".to_vec(), b"abcdef".to_vec(), 0, Vec::new())
    );
}

#[test]
async fn read_body_refuses_a_body_with_another_length() {
    let short = read_body(chunks(&["abc", "de"]), Some(6)).await;
    let long = read_body(chunks(&["abc", "def"]), Some(4)).await;
    let empty = read_body(chunks(&[]), Some(1)).await;

    assert_eq!(
        (
            short.map_err(length_error),
            long.map_err(length_error),
            empty.map_err(length_error)
        ),
        (
            Err(Some(BodyLengthError {
                expected: 6,
                read: 5
            })),
            Err(Some(BodyLengthError {
                expected: 4,
                read: 6
            })),
            Err(Some(BodyLengthError {
                expected: 1,
                read: 0
            }))
        )
    );
}

#[test]
async fn read_body_stops_at_the_first_chunk_past_the_expected_length() {
    // The read gets the error of the transport only if it reads the chunk after the one that
    // goes past the length.
    let body = futures::stream::iter([
        Ok(Bytes::from_static(b"abc")),
        Ok(Bytes::from_static(b"def")),
        Err(anyhow!("the connection closed")),
    ]);

    let result = read_body(body, Some(4)).await;

    assert_eq!(
        result.map_err(length_error),
        Err(Some(BodyLengthError {
            expected: 4,
            read: 6
        }))
    );
}

#[test]
async fn read_body_gives_the_error_of_a_chunk() {
    let body = || {
        futures::stream::iter([
            Ok(Bytes::from_static(b"ab")),
            Err(anyhow!("the connection closed")),
        ])
    };

    let with_length = read_body(body(), Some(6)).await;
    let without_length = read_body(body(), None).await;

    assert_eq!(
        (
            with_length.map_err(|error| error.to_string()),
            without_length.map_err(|error| error.to_string())
        ),
        (
            Err("the connection closed".to_string()),
            Err("the connection closed".to_string())
        )
    );
}

#[test]
async fn read_body_gives_an_error_for_a_length_that_it_cannot_reserve() {
    let result = read_body(chunks(&["abc"]), Some(u64::MAX)).await;

    assert_eq!(
        result.map_err(|error| error.is::<TryReserveError>()),
        Err(true)
    );
}

#[test]
fn cut_range_keeps_the_buffer_of_the_blob() {
    let blob = || b"abcdef".to_vec();
    let inside = cut_range(blob(), 1, 3).unwrap();
    let whole = cut_range(blob(), 0, 5).unwrap();
    let last_byte = cut_range(blob(), 5, 5).unwrap();
    let outside = [(0, 6), (6, 6), (3, 2), (u64::MAX, u64::MAX)];

    assert_eq!(
        (
            (inside.capacity(), inside),
            (whole.capacity(), whole),
            (last_byte.capacity(), last_byte),
            outside.map(|(start, end)| cut_range(blob(), start, end)),
            cut_range(Vec::new(), 0, 0)
        ),
        (
            (6, b"bcd".to_vec()),
            (6, b"abcdef".to_vec()),
            (6, b"f".to_vec()),
            outside.map(|(start, end)| Err(BlobRangeError { start, end })),
            Err(BlobRangeError { start: 0, end: 0 })
        )
    );
}

#[test]
async fn get_raw_reads_the_body_into_a_buffer_of_its_content_length() {
    // The body comes in frames. A buffer that grows as the frames arrive gets more capacity than
    // the body.
    let body = letters(1_000);
    let (storage, _) = scripted_storage("", {
        let body = body.clone();
        move |_, _| Answer {
            content_length: Some(body.len()),
            frame_bytes: Some(100),
            ..Answer::new(200, body.clone())
        }
    });

    let bytes = storage
        .get_raw("test", "get-raw", namespace(), Path::new("blob"))
        .await
        .unwrap()
        .unwrap();

    assert_eq!((bytes.capacity(), bytes), (1_000, body.into_bytes()));
}

#[test]
async fn get_raw_slice_reads_the_range_into_a_buffer_of_its_length() {
    // The body comes in frames. A buffer that grows as the frames arrive gets more capacity than
    // the body.
    let body = letters(1_000);
    let (storage, _) = scripted_storage("", {
        let body = body.clone();
        move |_, _| Answer {
            frame_bytes: Some(100),
            ..Answer::partial(Some("bytes 1-1000/2000"), &body)
        }
    });

    let bytes = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            1,
            1_000,
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!((bytes.capacity(), bytes), (1_000, body.into_bytes()));
}

#[test]
async fn get_raw_slice_cuts_the_range_out_of_a_200_response_in_its_buffer() {
    // A buffer of the length of the range would show that the backend made a copy of the range.
    let body = letters(1_000);
    let body_reads = Arc::new(AtomicUsize::new(0));
    let (storage, _) = scripted_storage("", {
        let body = body.clone();
        move |_, _| Answer::whole_object(&body, &body_reads)
    });

    let bytes = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            1,
            3,
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!((bytes.capacity(), bytes), (1_000, b"bcd".to_vec()));
}

#[test]
async fn get_raw_slice_refuses_a_body_with_another_length_than_the_range() {
    let (storage, _) = scripted_storage("", |request, _| match request.range.as_deref() {
        Some("bytes=0-2") => Answer::partial(Some("bytes 0-2/6"), "a"),
        _ => Answer::partial(Some("bytes 3-4/6"), "def"),
    });
    let read = |start, end| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            start,
            end,
        )
    };

    let short = read(0, 2).await.unwrap_err();
    let long = read(3, 4).await.unwrap_err();

    assert_eq!(
        (
            short.to_string(),
            length_error(short),
            long.to_string(),
            length_error(long)
        ),
        (
            "the byte range 0-2".to_string(),
            Some(BodyLengthError {
                expected: 3,
                read: 1
            }),
            "the byte range 3-4".to_string(),
            Some(BodyLengthError {
                expected: 2,
                read: 3
            })
        )
    );
}

#[test]
async fn get_raw_slice_retries_a_server_error_but_not_a_missing_object() {
    let (storage, requests) = scripted_storage("", |request, earlier| {
        if request.uri.contains("missing") {
            Answer::new(404, NO_SUCH_KEY)
        } else if earlier == 0 {
            Answer::new(500, INTERNAL_ERROR)
        } else {
            Answer::new(200, "abcdef")
        }
    });
    let read = |path: &'static str, start: u64, end: u64| {
        storage.get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new(path),
            start,
            end,
        )
    };

    let after_a_server_error = read("blob", 0, 2).await.unwrap();
    let missing = read("missing", 0, 2).await.unwrap();

    assert_eq!(
        (after_a_server_error, missing, sent(&requests).len()),
        (Some(b"abc".to_vec()), None, 3)
    );
}

#[test]
async fn get_raw_slice_retries_a_transport_error() {
    // The first attempt gets an I/O error of the transport, with no response, and the second
    // gets the full object. The SDK gives the error as `SdkError::DispatchFailure`, so the test
    // holds the `_` arm of `is_get_object_error_retriable` through that variant. A
    // `ConnectorError::timeout` takes the same path: `SdkError::TimeoutError` comes from the
    // attempt timeout of the SDK, not from the transport. The assertion cannot tell the error
    // from a 500, which a script could send in its place; what the test holds is that the arm
    // keeps `true`, which a 500 does not reach.
    let (storage, requests) = scripted_storage("", |_, earlier| match earlier {
        0 => Answer::transport_error(ConnectorError::io("connection reset".into())),
        _ => Answer::new(200, "abcdef"),
    });

    let result = storage
        .get_raw_slice(
            "test",
            "get-raw-slice",
            namespace(),
            Path::new("blob"),
            0,
            2,
        )
        .await
        .unwrap();

    assert_eq!((result, sent(&requests).len()), (Some(b"abc".to_vec()), 2));
}

#[test]
async fn a_put_that_s3_rejects_sends_one_request() {
    // One `PutObject` carries the whole blob and accepts 5 GiB of it, so an attempt that sends
    // a body which S3 rejects costs the time of that body and gives the same answer again. The
    // retry loop makes 3 attempts, and it stops at the first of them here: the write of the
    // blob, and the write of the marker object of a directory, which `create_dir` sends
    // through the same predicate.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(400, ENTITY_TOO_LARGE));

    let written = storage
        .put_raw("test", "put-raw", namespace(), Path::new("blob"), b"x")
        .await;
    let created = storage
        .create_dir("test", "create-dir", namespace(), Path::new("dir"))
        .await;

    assert_eq!(
        (
            written.is_err(),
            created.is_err(),
            sent(&requests)
                .iter()
                .map(|request| request.method.clone())
                .collect::<Vec<_>>()
        ),
        (true, true, vec!["PUT".to_string(), "PUT".to_string()])
    );
}

#[test]
async fn a_put_that_the_model_names_a_fault_of_the_request_sends_one_request() {
    // The S3 model names `InvalidRequest` as an error of `PutObject`, so the SDK gives the
    // `PutObjectError::InvalidRequest` variant for the code and the backend reads the variant
    // and not the status. The script gives the code with the status 500, which the status rule
    // alone would send again: the model says that the request is the fault, so one more
    // attempt of the same request gets the same answer.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(500, INVALID_REQUEST));

    let written = storage
        .put_raw("test", "put-raw", namespace(), Path::new("blob"), b"x")
        .await;

    assert_eq!((written.is_err(), sent(&requests).len()), (true, 1));
}

#[test]
async fn a_put_that_one_more_attempt_can_pass_goes_again() {
    // The retry loop makes 3 attempts. A fault of the server keeps the loop, and so does a 4xx
    // whose code asks for one more attempt: S3 gives `RequestTimeout` with the status 400, and
    // `SlowDown` comes with the status 503, which keeps the loop by its status.
    let (after_a_server_error, server_error_requests) =
        scripted_storage("", |_, earlier| match earlier {
            0 => Answer::new(500, INTERNAL_ERROR),
            _ => Answer::new(200, ""),
        });
    let (timed_out, timeout_requests) =
        scripted_storage("", |_, _| Answer::new(400, REQUEST_TIMEOUT));
    let (slowed_down, slow_down_requests) =
        scripted_storage("", |_, _| Answer::new(503, SLOW_DOWN));
    let write = |storage: S3BlobStorage| async move {
        storage
            .put_raw("test", "put-raw", namespace(), Path::new("blob"), b"x")
            .await
            .is_ok()
    };

    let after_a_server_error = write(after_a_server_error).await;
    let timed_out = write(timed_out).await;
    let slowed_down = write(slowed_down).await;

    assert_eq!(
        (
            (after_a_server_error, sent(&server_error_requests).len()),
            (timed_out, sent(&timeout_requests).len()),
            (slowed_down, sent(&slow_down_requests).len())
        ),
        ((true, 2), (false, 3), (false, 3))
    );
}

#[test]
async fn a_put_that_a_throttling_code_answers_goes_again() {
    // `RETRIABLE_SERVICE_ERROR_CODES` holds every code of `THROTTLING_ERRORS` and of
    // `TRANSIENT_ERRORS`, which are the codes that the SDK itself sends again. A service behind
    // the S3 API can give a throttling code with a 4xx that is not 408 and not 429, and the
    // status rule alone would make a permanent error of that answer: the retry loop would stop
    // at an answer which asks for one more attempt. The loop makes 3 attempts and makes all 3
    // here. The filesystem snapshot of a worker writes to S3, so a `PutObject` that a throttle
    // answers must not reach the caller as a permanent error.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(400, THROTTLING_EXCEPTION));

    let written = storage
        .put_raw("test", "put-raw", namespace(), Path::new("blob"), b"x")
        .await;

    assert_eq!((written.is_err(), sent(&requests).len()), (true, 3));
}

#[test]
async fn a_put_that_an_internal_error_code_answers_goes_again() {
    // The `PutObject` classifier of the SDK adds `InternalError` to `TRANSIENT_ERRORS`, so
    // `RETRIABLE_SERVICE_ERROR_CODES` holds the code as well. S3 gives the code with the status
    // 500, which keeps the retry loop by its status, and a service behind the S3 API can give
    // the code with a 4xx, which the status rule alone would make a permanent error of. The
    // loop makes 3 attempts and makes all 3 here. The filesystem snapshot of a worker writes to
    // S3, so a `PutObject` that this code answers must not reach the caller as a permanent
    // error.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(400, INTERNAL_ERROR));

    let written = storage
        .put_raw("test", "put-raw", namespace(), Path::new("blob"), b"x")
        .await;

    assert_eq!((written.is_err(), sent(&requests).len()), (true, 3));
}

/// The backend holds its own copy of the codes that the SDK sends again, because `aws-runtime`
/// is the runtime support of the SDK and says that nothing uses it directly. The crate is a dev
/// dependency, so this test reads the two lists and the backend does not. A code that a later
/// version of the SDK adds to either list fails this test.
///
/// The test reads the two lists and nothing else. The classifier of one operation can add a
/// code of its own, which is in no list and is no constant: the `PutObject` classifier adds
/// `InternalError` (`RuntimePlugin for PutObject` in the generated `aws-sdk-s3` source
/// `src/operation/put_object.rs`). This test cannot see such a code, so a reader who wants to
/// check `RETRIABLE_SERVICE_ERROR_CODES` against it reads that classifier.
#[test]
fn the_retriable_codes_hold_every_code_that_the_sdk_sends_again() {
    let missing = THROTTLING_ERRORS
        .iter()
        .chain(TRANSIENT_ERRORS)
        .copied()
        .filter(|code| !RETRIABLE_SERVICE_ERROR_CODES.contains(code))
        .collect::<Vec<_>>();

    assert_eq!(missing, Vec::<&str>::new());
}

/// The key namespace of S3 is flat, so a blob at `a` and the marker of the directory `a` are two
/// objects that S3 holds at the same time. `list_dir` gives the path `a` for the blob, and the
/// parent of the marker, which is also the path `a`.
///
/// MinIO holds both objects, but its `ListObjectsV2` gives one key of the two, not both, so it
/// cannot give this response. The scripted transport is the one seam that holds this rule.
#[test]
async fn list_dir_gives_a_blob_and_the_marker_of_its_directory_one_time() {
    let prefix = namespace_prefix();
    let listing = list_page(
        &[
            (format!("{prefix}/a"), 5),
            (format!("{prefix}/a/__dir_marker"), 0),
        ],
        None,
    );
    let (storage, _) = scripted_storage("", move |_, _| Answer::new(200, listing.clone()));

    let entries = storage
        .list_dir("test", "list-dir", namespace(), Path::new(""))
        .await
        .unwrap();

    assert_eq!(entries, vec![PathBuf::from("a")]);
}

/// A `delete` of the blob at `a` removes the key `a` and keeps the marker of the directory `a`,
/// because the backend does not remove a marker on a write or on a delete of a blob. The
/// directory that `create_dir` made is still there, so `list_dir` still gives the path `a`.
#[test]
async fn list_dir_gives_a_directory_whose_blob_is_deleted() {
    let prefix = namespace_prefix();
    let listing = list_page(&[(format!("{prefix}/a/__dir_marker"), 0)], None);
    let (storage, _) = scripted_storage("", move |_, _| Answer::new(200, listing.clone()));

    let entries = storage
        .list_dir("test", "list-dir", namespace(), Path::new(""))
        .await
        .unwrap();

    assert_eq!(entries, vec![PathBuf::from("a")]);
}

#[test]
async fn list_blobs_below_skips_directory_markers_and_keeps_sizes() {
    let prefix = format!("objects/{}", namespace_prefix());
    let first_page = list_page(
        &[
            (format!("{prefix}/tree/"), 0),
            (format!("{prefix}/tree/a"), 1),
            (format!("{prefix}/tree/x/__dir_marker"), 0),
        ],
        Some("page-2"),
    );
    let second_page = list_page(
        &[
            (format!("{prefix}/tree/x/b"), 2),
            (format!("{prefix}/tree/x/y/c"), 3),
        ],
        None,
    );
    let (storage, requests) = scripted_storage("objects", move |request, _| {
        if request.uri.contains("continuation-token=page-2") {
            Answer::new(200, second_page.clone())
        } else {
            Answer::new(200, first_page.clone())
        }
    });

    let mut listed = storage
        .list_blobs_below("test", "list", namespace(), Path::new("tree"))
        .await
        .unwrap()
        .into_vec();
    listed.sort();

    assert_eq!(
        (listed, sent(&requests).len()),
        (
            vec![
                listed_blob("tree/a", 1),
                listed_blob("tree/x/b", 2),
                listed_blob("tree/x/y/c", 3)
            ],
            2
        )
    );
}

#[test]
async fn list_page_sends_bounded_seek_requests_and_resumes_after_delete() {
    let expected_prefix = format!("objects/{}/tree/", namespace_prefix());
    let (storage, requests) = scripted_storage("objects", move |request, index| {
        let uri = url::Url::parse(&request.uri).unwrap();
        if index == 4 {
            assert_eq!(request.method, "DELETE");
            assert!(uri.path().ends_with(&format!("/{expected_prefix}a")));
            return Answer::new(204, "");
        }
        let (limit, after, entries, next) = match index {
            0 => ("1", None, vec![("", 0)], Some("unused")),
            1 => ("1", Some(""), vec![("/", 0)], Some("unused")),
            2 => ("1", Some("/"), vec![("__dir_marker", 0)], Some("unused")),
            3 => ("1", Some("__dir_marker"), vec![("a", 7)], Some("unused")),
            5 => ("2", Some("a"), vec![("a-", 8), ("a/b", 9)], None),
            _ => panic!("unexpected request {request:?}"),
        };
        let key = |suffix| format!("{expected_prefix}{suffix}");
        let query = uri
            .query_pairs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(request.method, "GET");
        assert_eq!(
            query.get("list-type").map(|value| value.as_ref()),
            Some("2")
        );
        assert_eq!(
            query.get("max-keys").map(|value| value.as_ref()),
            Some(limit)
        );
        assert_eq!(
            query.get("prefix").map(|value| value.as_ref()),
            Some(expected_prefix.as_str())
        );
        assert_eq!(
            query.get("start-after").map(|value| value.as_ref()),
            after.map(key).as_deref()
        );
        assert!(!query.contains_key("continuation-token"));
        assert!(!query.contains_key("delimiter"));
        let entries = entries
            .into_iter()
            .map(|(suffix, size)| (key(suffix), size))
            .collect::<Vec<_>>();
        Answer::new(200, list_page(&entries, next))
    });

    let prefix = Path::new("tree");
    let mut cursor = None;
    for request_count in 1..=3 {
        let markers = storage
            .list_page("test", "page", namespace(), prefix, cursor.as_ref(), 1)
            .await
            .unwrap();
        assert!(markers.blobs.is_empty());
        assert!(markers.next_cursor.is_some());
        assert_eq!(sent(&requests).len(), request_count);
        cursor = markers.next_cursor;
    }
    let first = storage
        .list_page("test", "page", namespace(), prefix, cursor.as_ref(), 1)
        .await
        .unwrap();
    assert_eq!(first.blobs, vec![listed_blob("tree/a", 7)]);
    assert_eq!(sent(&requests).len(), 4);
    let cursor = first.next_cursor.unwrap();
    storage
        .delete("test", "delete", namespace(), &first.blobs[0].path)
        .await
        .unwrap();
    let second = storage
        .list_page(
            "test",
            "page",
            namespace(),
            Path::new("./tree/"),
            Some(&cursor),
            2,
        )
        .await
        .unwrap();
    assert_eq!(
        second.blobs,
        vec![listed_blob("tree/a-", 8), listed_blob("tree/a/b", 9)]
    );
    assert_eq!(second.next_cursor, None);
    assert_eq!(sent(&requests).len(), 6);
}

#[test]
async fn list_blobs_below_fails_when_a_key_has_no_size() {
    let key = format!("{}/tree/a", namespace_prefix());
    let page = list_page_without_size(&key);
    let (storage, _) = scripted_storage("", move |_, _| Answer::new(200, page.clone()));

    let error = storage
        .list_blobs_below("test", "list", namespace(), Path::new("tree"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("S3 gave no size for the key {key}")
    );
}

#[test]
async fn put_raw_rejects_a_name_that_breaks_a_rule_without_a_request() {
    // The key of `namespace()` in a storage without an object prefix is the 36 bytes of the
    // nil UUID, `/`, and the name. The last name has 988 bytes, so its key has 1025.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let names = [
        "a\0b".to_string(),
        " . ".to_string(),
        "a/ .. /b".to_string(),
        "a\\..\\b".to_string(),
        "dir/__dir_marker".to_string(),
        "a".repeat(988),
    ];

    let errors = futures::stream::iter(&names)
        .then(|name| async {
            storage
                .put_raw("test", "put-raw", namespace(), Path::new(name), b"x")
                .await
                .map_err(name_error)
        })
        .collect::<Vec<_>>()
        .await;

    assert_eq!(
        (errors, sent(&requests).len()),
        (
            vec![
                Err(Some(BlobNameError::NulByte)),
                Err(Some(BlobNameError::DotSegment {
                    segment: " . ".to_string()
                })),
                Err(Some(BlobNameError::DotSegment {
                    segment: " .. ".to_string()
                })),
                Err(Some(BlobNameError::DotSegment {
                    segment: "..".to_string()
                })),
                Err(Some(BlobNameError::Reserved {
                    marker: "__dir_marker"
                })),
                Err(Some(BlobNameError::TooLong {
                    length: 1025,
                    max: 1024
                })),
            ],
            0
        )
    );
}

#[test]
async fn the_key_limit_counts_bytes_of_utf8_and_not_characters() {
    // Each name has 600 characters, which is under the limit. The first has 1200 bytes,
    // because `é` has 2 bytes of UTF-8, so its key has 1237. The second has 600 bytes.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let storage = &storage;
    let write = |name: String| async move {
        storage
            .put_raw("test", "put-raw", namespace(), Path::new(&name), b"x")
            .await
            .map_err(name_error)
    };

    let multi_byte = write("é".repeat(600)).await;
    let single_byte = write("a".repeat(600)).await;

    assert_eq!(
        (multi_byte, single_byte, sent(&requests).len()),
        (
            Err(Some(BlobNameError::TooLong {
                length: 1237,
                max: 1024
            })),
            Ok(()),
            1
        )
    );
}

#[test]
async fn the_key_limit_counts_the_namespace_prefix() {
    // The prefix of `namespace()` is `objects/`, the 36 bytes of the nil UUID, and `/`: 45
    // bytes. A name of 979 bytes gives a key of 1024 bytes, and a name of 980 bytes a key of
    // 1025, although both names have fewer than 1024 bytes on their own.
    let (storage, requests) = scripted_storage("objects", |_, _| Answer::new(200, ""));
    let storage = &storage;
    let write = |name: String| async move {
        storage
            .put_raw("test", "put-raw", namespace(), Path::new(&name), b"x")
            .await
            .map_err(name_error)
    };

    let at_the_limit = write("a".repeat(979)).await;
    let over_the_limit = write("a".repeat(980)).await;

    assert_eq!(
        (
            at_the_limit,
            over_the_limit,
            sent(&requests)
                .iter()
                .map(|request| {
                    request.uri.contains(&format!(
                        "/objects/{}/{}?",
                        namespace_prefix(),
                        "a".repeat(979)
                    ))
                })
                .collect::<Vec<_>>()
        ),
        (
            Ok(()),
            Err(Some(BlobNameError::TooLong {
                length: 1025,
                max: 1024
            })),
            vec![true]
        )
    );
}

#[test]
async fn a_name_that_ends_with_the_marker_is_rejected_and_the_error_names_it() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));

    let written = storage
        .put_raw(
            "test",
            "put-raw",
            namespace(),
            Path::new("dir/__dir_marker"),
            b"x",
        )
        .await
        .unwrap_err();
    let created = storage
        .create_dir("test", "create-dir", namespace(), Path::new("__dir_marker"))
        .await
        .unwrap_err();

    assert_eq!(
        (
            written.to_string().contains("__dir_marker"),
            created.to_string().contains("__dir_marker"),
            name_error(written),
            name_error(created),
            sent(&requests).len()
        ),
        (
            true,
            true,
            Some(BlobNameError::Reserved {
                marker: "__dir_marker"
            }),
            Some(BlobNameError::Reserved {
                marker: "__dir_marker"
            }),
            0
        )
    );
}

#[test]
async fn a_name_with_the_marker_in_the_middle_is_written_read_and_listed() {
    // The marker is reserved as the last segment only. This test shows what a name with the
    // marker as a middle segment does: the backend sends it to S3 as the guest wrote it, gives
    // the object back under it, and keeps it in the blob listing, because the filter of the
    // listing reads the last segment only.
    let prefix = namespace_prefix();
    let listing = list_page(
        &[
            (format!("{prefix}/tree/__dir_marker/b"), 1),
            (format!("{prefix}/tree/x/__dir_marker"), 0),
        ],
        None,
    );
    let (storage, requests) = scripted_storage("", move |request, _| {
        if request.is_list_objects() {
            Answer::new(200, listing.clone())
        } else if request.method == "GET" {
            Answer::new(200, "b")
        } else {
            Answer::new(200, "")
        }
    });
    let path = Path::new("tree/__dir_marker/b");

    storage
        .put_raw("test", "put-raw", namespace(), path, b"b")
        .await
        .unwrap();
    let read = storage
        .get_raw("test", "get-raw", namespace(), path)
        .await
        .unwrap();
    let listed = storage
        .list_blobs_below("test", "list", namespace(), Path::new("tree"))
        .await
        .unwrap();

    assert_eq!(
        (
            read,
            listed.into_vec(),
            sent(&requests)
                .iter()
                .map(|request| (
                    request.method.clone(),
                    request.uri.contains("/tree/__dir_marker/b")
                ))
                .collect::<Vec<_>>()
        ),
        (
            Some(b"b".to_vec()),
            vec![listed_blob("tree/__dir_marker/b", 1)],
            vec![
                ("PUT".to_string(), true),
                ("GET".to_string(), true),
                ("GET".to_string(), false)
            ]
        )
    );
}

#[test]
async fn create_dir_writes_the_marker_and_the_listing_leaves_it_out() {
    let prefix = namespace_prefix();
    let listing = list_page(
        &[
            (format!("{prefix}/tree/__dir_marker"), 0),
            (format!("{prefix}/tree/a"), 1),
        ],
        None,
    );
    // A `HEAD` of `tree` itself finds nothing, because S3 has no directory object of its own,
    // and the listing that `exists` falls back on (the one with `start-after`) finds nothing
    // either. The object at `tree/__dir_marker` is therefore the one thing that can make
    // `exists` give `Directory`.
    let (storage, requests) = scripted_storage("", move |request, _| {
        if request.is_list_objects() {
            if request.uri.contains("start-after") {
                Answer::new(200, list_page(&[], None))
            } else {
                Answer::new(200, listing.clone())
            }
        } else if request.method == "HEAD" && !request.uri.ends_with("__dir_marker") {
            Answer::new(404, "")
        } else {
            Answer::new(200, "")
        }
    });

    storage
        .create_dir("test", "create-dir", namespace(), Path::new("tree"))
        .await
        .unwrap();
    let marked = storage
        .exists("test", "exists", namespace(), Path::new("tree"))
        .await
        .unwrap();
    let listed = storage
        .list_blobs_below("test", "list", namespace(), Path::new("tree"))
        .await
        .unwrap();

    assert_eq!(
        (
            marked,
            listed.into_vec(),
            sent(&requests)
                .iter()
                .map(|request| (
                    request.method.clone(),
                    request
                        .uri
                        .contains(&format!("/{prefix}/tree/__dir_marker"))
                ))
                .collect::<Vec<_>>()
        ),
        (
            ExistsResult::Directory,
            vec![listed_blob("tree/a", 1)],
            vec![
                ("PUT".to_string(), true),
                ("HEAD".to_string(), false),
                ("HEAD".to_string(), true),
                ("GET".to_string(), false)
            ]
        )
    );
}

#[test]
async fn create_dir_rejects_a_directory_whose_marker_does_not_fit_the_key_limit() {
    // The name has 987 bytes, so its key has 1024 bytes and a blob can have it. The key of
    // the marker of a directory with the name has 13 bytes more.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let name = "a".repeat(987);

    let written = storage
        .put_raw("test", "put-raw", namespace(), Path::new(&name), b"x")
        .await
        .map_err(name_error);
    let created = storage
        .create_dir("test", "create-dir", namespace(), Path::new(&name))
        .await
        .map_err(name_error);

    assert_eq!(
        (written, created, sent(&requests).len()),
        (
            Ok(()),
            Err(Some(BlobNameError::TooLong {
                length: 1037,
                max: 1024
            })),
            1
        )
    );
}

#[test]
async fn exists_tells_the_truth_for_a_name_whose_marker_does_not_fit_the_key_limit() {
    // The key of a name of 975 bytes has 1012 bytes, so the key of the marker of a directory
    // with that name has 1025 and does not fit. A child of that directory still fits: the key
    // of a child with a name of one byte has 1014 bytes. No marker object of such a directory
    // can be there, so `exists` sends no request for one, and the objects below the prefix
    // decide. A name that is too long for a marker is a name that a blob can still have, so
    // an error here would tell a guest that its question is invalid when `exists` can give
    // `Directory` or `DoesNotExist`.
    let name = "a".repeat(975);
    let prefix = namespace_prefix();
    let with_a_child = list_page(&[(format!("{prefix}/{name}/c"), 1)], None);
    let (with_child, with_child_requests) = scripted_storage("", move |request, _| {
        if request.is_list_objects() {
            Answer::new(200, with_a_child.clone())
        } else {
            Answer::new(404, "")
        }
    });
    let (empty, empty_requests) = scripted_storage("", |request, _| {
        if request.is_list_objects() {
            Answer::new(200, list_page(&[], None))
        } else {
            Answer::new(404, "")
        }
    });

    let directory = with_child
        .exists("test", "exists", namespace(), Path::new(&name))
        .await
        .map_err(name_error);
    let nothing = empty
        .exists("test", "exists", namespace(), Path::new(&name))
        .await
        .map_err(name_error);

    let with_child_sent = sent(&with_child_requests);
    let empty_sent = sent(&empty_requests);
    assert_eq!(
        (
            directory,
            nothing,
            with_child_sent
                .iter()
                .chain(empty_sent.iter())
                .map(|request| (request.method.clone(), request.uri.contains("__dir_marker")))
                .collect::<Vec<_>>()
        ),
        (
            Ok(ExistsResult::Directory),
            Ok(ExistsResult::DoesNotExist),
            vec![
                ("HEAD".to_string(), false),
                ("GET".to_string(), false),
                ("HEAD".to_string(), false),
                ("GET".to_string(), false)
            ]
        )
    );
}

#[test]
async fn get_metadata_gives_none_for_a_missing_name_whose_marker_does_not_fit_the_key_limit() {
    // The key of a name of 987 bytes has 1024 bytes, the most that S3 accepts, so the key of
    // the marker of a directory with that name has 1037 and does not fit. `put_raw` writes a
    // blob at that name, so a question about it is a valid question, and nothing is there:
    // one `HEAD` of the name, no request for a marker, and `None`.
    let name = "a".repeat(987);
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(404, ""));

    let metadata = storage
        .get_metadata("test", "get-metadata", namespace(), Path::new(&name))
        .await
        .map(|metadata| metadata.is_some())
        .map_err(name_error);

    assert_eq!(
        (
            metadata,
            sent(&requests)
                .iter()
                .map(|request| (request.method.clone(), request.uri.contains("__dir_marker")))
                .collect::<Vec<_>>()
        ),
        (Ok(false), vec![("HEAD".to_string(), false)])
    );
}

/// The value that one operation at a root path gives when it gives no error.
#[derive(Debug, PartialEq)]
enum RootValue {
    /// The bytes of a read, or nothing.
    Bytes(Option<Vec<u8>>),
    /// Tells if a read of a stream or of metadata found something.
    Found(bool),
    /// A write, a delete, `create_dir`, a copy or a move ended with no error.
    Done,
    /// The answer of `delete_dir`.
    Deleted(Option<u64>),
    /// The answer of `exists`.
    Exists(ExistsResult),
    /// The answer of `put_raw_if_absent`.
    Put(PutIfAbsent),
}

/// The answer of one operation at a root path, and the number of requests that it sent. An
/// answer is the value, or the `BlobNameError` of the error.
type RootAnswer = (
    &'static str,
    Result<RootValue, Option<BlobNameError>>,
    usize,
);

/// Runs the call, and gives its answer and the number of requests that it sent. `value` makes
/// the value of the answer from the result of the call.
async fn root_answer<T>(
    requests: &SentRequests,
    operation: &'static str,
    call: impl Future<Output = anyhow::Result<T>>,
    value: impl FnOnce(T) -> RootValue,
) -> RootAnswer {
    let before = sent(requests).len();
    let answer = call.await.map(value).map_err(name_error);
    (operation, answer, sent(requests).len() - before)
}

/// Gives the answer of each operation that reads, writes or deletes a blob at `root`, and of
/// `create_dir`, `delete_dir` and `exists` at `root`.
async fn root_answers(
    storage: &S3BlobStorage,
    requests: &SentRequests,
    root: &'static str,
) -> Vec<RootAnswer> {
    let path = Path::new(root);
    let data = b"payload".to_vec();
    let stream = (&data)
        .map_item(|item| item.map_err(widen_infallible))
        .map_error(widen_infallible)
        .erased();
    let label = "test";
    let done = |()| RootValue::Done;
    vec![
        root_answer(
            requests,
            "get_raw",
            storage.get_raw(label, "get-raw", namespace(), path),
            RootValue::Bytes,
        )
        .await,
        root_answer(
            requests,
            "get_stream",
            storage.get_stream(label, "get-stream", namespace(), path),
            |stream| RootValue::Found(stream.is_some()),
        )
        .await,
        root_answer(
            requests,
            "get_range_stream(0, 0)",
            storage.get_range_stream(label, "get-range-stream", namespace(), path, 0, 0),
            |stream| RootValue::Found(stream.is_some()),
        )
        .await,
        root_answer(
            requests,
            "get_range_stream(0, 1)",
            storage.get_range_stream(label, "get-range-stream", namespace(), path, 0, 1),
            |stream| RootValue::Found(stream.is_some()),
        )
        .await,
        root_answer(
            requests,
            "get_raw_slice",
            storage.get_raw_slice(label, "get-raw-slice", namespace(), path, 0, 0),
            RootValue::Bytes,
        )
        .await,
        root_answer(
            requests,
            "get_metadata",
            storage.get_metadata(label, "get-metadata", namespace(), path),
            |metadata| RootValue::Found(metadata.is_some()),
        )
        .await,
        root_answer(
            requests,
            "put_raw",
            storage.put_raw(label, "put-raw", namespace(), path, &data),
            done,
        )
        .await,
        root_answer(
            requests,
            "put_raw_if_absent",
            storage.put_raw_if_absent(label, "put-raw-if-absent", namespace(), path, &data),
            RootValue::Put,
        )
        .await,
        root_answer(
            requests,
            "put_stream",
            storage.put_stream(label, "put-stream", namespace(), path, &stream),
            done,
        )
        .await,
        root_answer(
            requests,
            "delete",
            storage.delete(label, "delete", namespace(), path),
            done,
        )
        .await,
        root_answer(
            requests,
            "delete_many",
            storage.delete_many(label, "delete-many", namespace(), &[path.to_path_buf()]),
            done,
        )
        .await,
        root_answer(
            requests,
            "create_dir",
            storage.create_dir(label, "create-dir", namespace(), path),
            done,
        )
        .await,
        root_answer(
            requests,
            "delete_dir",
            storage.delete_dir(label, "delete-dir", namespace(), path),
            RootValue::Deleted,
        )
        .await,
        root_answer(
            requests,
            "exists",
            storage.exists(label, "exists", namespace(), path),
            RootValue::Exists,
        )
        .await,
        root_answer(
            requests,
            "copy from the root",
            storage.copy(label, "copy", namespace(), path, Path::new("blob")),
            done,
        )
        .await,
        root_answer(
            requests,
            "copy to the root",
            storage.copy(label, "copy", namespace(), Path::new("blob"), path),
            done,
        )
        .await,
        root_answer(
            requests,
            "move from the root",
            storage.r#move(label, "move", namespace(), path, Path::new("blob")),
            done,
        )
        .await,
        root_answer(
            requests,
            "move to the root",
            storage.r#move(label, "move", namespace(), Path::new("blob"), path),
            done,
        )
        .await,
    ]
}

#[test]
async fn a_root_path_sends_no_request() {
    // A root path is a directory, so the trait documents each answer at it without a look at
    // the bucket. The script answers each request with an object, so an operation that sends a
    // request at a root path finds something there and gives another answer.
    let (storage, requests) = scripted_storage("", |_, _| Answer {
        last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT"),
        ..Answer::new(200, "x")
    });
    let roots = ["", ".", "./", "././"];

    let answers = futures::stream::iter(roots)
        .then(|root| root_answers(&storage, &requests, root))
        .collect::<Vec<_>>()
        .await;

    let no_name = || {
        Err(Some(BlobNameError::NoName {
            path: PathBuf::new(),
        }))
    };
    let expected = roots.map(|_| {
        vec![
            ("get_raw", Ok(RootValue::Bytes(None)), 0),
            ("get_stream", Ok(RootValue::Found(false)), 0),
            ("get_range_stream(0, 0)", Ok(RootValue::Found(false)), 0),
            ("get_range_stream(0, 1)", Ok(RootValue::Found(false)), 0),
            ("get_raw_slice", Ok(RootValue::Bytes(None)), 0),
            ("get_metadata", Ok(RootValue::Found(false)), 0),
            ("put_raw", no_name(), 0),
            ("put_raw_if_absent", no_name(), 0),
            ("put_stream", no_name(), 0),
            ("delete", Ok(RootValue::Done), 0),
            ("delete_many", Ok(RootValue::Done), 0),
            ("create_dir", Ok(RootValue::Done), 0),
            ("delete_dir", Ok(RootValue::Deleted(None)), 0),
            ("exists", Ok(RootValue::Exists(ExistsResult::Directory)), 0),
            ("copy from the root", no_name(), 0),
            ("copy to the root", no_name(), 0),
            ("move from the root", no_name(), 0),
            ("move to the root", no_name(), 0),
        ]
    });
    assert_eq!(answers, Vec::from(expected));
}

#[test]
async fn exists_gives_a_directory_for_a_root_path_and_sends_no_request() {
    // The root of a namespace is a directory, also when the bucket holds no object under its
    // prefix, so the answer needs no request of its own.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(404, ""));

    let root = storage
        .exists("test", "exists", namespace(), Path::new("."))
        .await
        .map_err(name_error);

    assert_eq!(
        (root, sent(&requests).len()),
        (Ok(ExistsResult::Directory), 0)
    );
}

#[test]
async fn the_reserved_rule_keeps_the_marker_object_of_a_directory_free() {
    // `create_dir("x")` records the directory `x` with an object at the key
    // `<prefix>/x/__dir_marker`, and `exists` reads that object as the mark of the directory.
    // `exists` sends its first `HEAD` for the key of the path itself, as the second request
    // below shows, so `exists("x/__dir_marker")` would send a `HEAD` for
    // `<prefix>/x/__dir_marker`, find the marker object of `x`, and give `File` for a
    // directory that the guest had just made. `get_metadata` would give the size of that
    // object, and `create_dir("x/__dir_marker")` would write its own marker one level below
    // it. The reserved rule keeps that one key for the backend: the three calls give the
    // permanent error and send no request.
    let prefix = namespace_prefix();
    let (storage, requests) = scripted_storage("", |request, _| {
        if request.method != "HEAD" {
            Answer::new(200, "")
        } else if request.uri.ends_with("__dir_marker") {
            Answer::object_head()
        } else {
            Answer::new(404, "")
        }
    });
    let marker_path = Path::new("x/__dir_marker");

    storage
        .create_dir("test", "create-dir", namespace(), Path::new("x"))
        .await
        .unwrap();
    let directory = storage
        .exists("test", "exists", namespace(), Path::new("x"))
        .await
        .map_err(name_error);
    let created = storage
        .create_dir("test", "create-dir", namespace(), marker_path)
        .await
        .map_err(name_error);
    let checked = storage
        .exists("test", "exists", namespace(), marker_path)
        .await
        .map_err(name_error);
    let described = storage
        .get_metadata("test", "get-metadata", namespace(), marker_path)
        .await
        .map(|metadata| metadata.is_some())
        .map_err(name_error);

    assert_eq!(
        (
            directory,
            created,
            checked,
            described,
            sent(&requests)
                .iter()
                .map(|request| (request.method.clone(), request.uri.clone()))
                .collect::<Vec<_>>()
        ),
        (
            Ok(ExistsResult::Directory),
            Err(Some(BlobNameError::Reserved {
                marker: "__dir_marker"
            })),
            Err(Some(BlobNameError::Reserved {
                marker: "__dir_marker"
            })),
            Err(Some(BlobNameError::Reserved {
                marker: "__dir_marker"
            })),
            vec![
                (
                    "PUT".to_string(),
                    format!("http://s3.test/custom-data/{prefix}/x/__dir_marker?x-id=PutObject")
                ),
                (
                    "HEAD".to_string(),
                    format!("http://s3.test/custom-data/{prefix}/x")
                ),
                (
                    "HEAD".to_string(),
                    format!("http://s3.test/custom-data/{prefix}/x/__dir_marker")
                ),
            ]
        )
    );
}

#[test]
async fn create_dir_at_a_root_path_sends_no_request() {
    // A path with no name in it is the root of the namespace, which needs no marker object:
    // the prefix of the namespace is there as soon as one object is below it. This is what
    // the matrix test `create_dir_at_a_root_path_leaves_nothing_behind` states for every
    // backend, and the S3 half of it belongs here, because a marker object at the root of a
    // namespace stays out of every listing of the backend: `list_dir` and `list_blobs_below`
    // leave the marker of the directory that they list out, so no call of `BlobStorage` could
    // see a stray one.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));

    for root_path in ["", ".", "./", "././"] {
        storage
            .create_dir("test", "create-dir", namespace(), Path::new(root_path))
            .await
            .unwrap_or_else(|err| panic!("create_dir({root_path:?}) gave {err}"));
    }

    assert_eq!(
        sent(&requests)
            .iter()
            .map(|request| request.uri.clone())
            .collect::<Vec<_>>(),
        Vec::<String>::new()
    );
}

/// Gives the method, the target and the copy source of each request, in the order of the
/// requests. A `CopyObject` is a `PUT` of the target key with the source key in its
/// `x-amz-copy-source` header, so these three show which request is a copy.
fn copy_requests(requests: &SentRequests) -> Vec<(String, String, Option<String>)> {
    sent(requests)
        .iter()
        .map(|request| {
            (
                request.method.clone(),
                request.uri.clone(),
                request.copy_source.clone(),
            )
        })
        .collect()
}

/// Gives the one `CopyObject` request of a copy from `from` to `to` in `namespace()`.
fn one_copy_request(from: &str, to: &str) -> Vec<(String, String, Option<String>)> {
    let prefix = namespace_prefix();
    vec![(
        "PUT".to_string(),
        format!("http://s3.test/custom-data/{prefix}/{to}?x-id=CopyObject"),
        Some(format!("/custom-data/{prefix}/{from}")),
    )]
}

#[test]
async fn copy_gives_a_missing_error_for_a_source_that_is_not_there_and_sends_one_request() {
    // The S3 model names one error of `CopyObject`, `ObjectNotInActiveTierError`, so a source key
    // that is not there comes as the code `NoSuchKey` in the body of the response, which the SDK
    // keeps in the metadata of a `CopyObjectError::Unhandled`. The backend's `copy_between_at`
    // reads that code as a source with no blob and gives false, and `copy` turns that answer into
    // a `BlobMissingError` that names the source. The backend sends the request one time: a retry cannot make the bucket
    // hold the source key. The storage sends 3 requests for a retriable error, which
    // `copy_retries_a_server_error` holds.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(404, NO_SUCH_KEY));

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), copy_requests(&requests)),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("from")
            })),
            one_copy_request("from", "to")
        )
    );
}

#[test]
async fn move_gives_a_missing_error_for_a_source_that_is_not_there_and_deletes_nothing() {
    // `move` is the default one of `BlobStorage`: the copy comes first, and the delete of the
    // source comes after it. The copy gives the error, so the delete does not run and the one
    // request of the move is that copy. No backend has a `move` of its own.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(404, NO_SUCH_KEY));

    let result = storage
        .r#move(
            "test",
            "move",
            namespace(),
            Path::new("from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), copy_requests(&requests)),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("from")
            })),
            one_copy_request("from", "to")
        )
    );
}

#[test]
async fn copy_retries_a_server_error() {
    // The first request gets a 500 and the second gets the result of the copy. The test of a
    // missing source key matches one code, so every other error of the service keeps its retry.
    let (storage, requests) = scripted_storage("", |_, earlier| match earlier {
        0 => Answer::new(500, INTERNAL_ERROR),
        _ => Answer::new(200, COPY_RESULT),
    });

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), sent(&requests).len()),
        (Ok(()), 2)
    );
}

#[test]
async fn copy_keeps_the_retry_of_a_bucket_that_is_not_there() {
    // A source key that is not there and a bucket that is not there are two conditions, and
    // the backend reads the code of the error to know which one it has. `NoSuchKey` says that
    // the bucket holds no object at the source key, which no retry can change, so the copy
    // gives a `BlobMissingError` and stops. `NoSuchBucket` says that the bucket itself is not
    // there, which is of the configuration of the storage, so the error keeps its retry and
    // the guest does not read "no blob at the path" for it.
    //
    // Each code comes with the status 404 (`com.amazonaws.s3#NoSuchBucket` in the S3 model,
    // and `ErrNoSuchBucket` in `cmd/api-errors.go` of MinIO), so a test of the status, or of
    // any code with that status, gives the same result for the two. The storage sends 3
    // requests for a retriable error, as `copy_retries_a_server_error` holds, and 1 request
    // for a source key that is not there.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(404, NO_SUCH_BUCKET));

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), copy_requests(&requests)),
        (Err(None), vec![one_copy_request("from", "to"); 3].concat())
    );
}

#[test]
async fn a_copy_onto_the_same_path_reads_the_key_of_the_source_and_no_more() {
    // The copy needs a blob at its source path, and the `HeadObject` of the key of that blob
    // gives the answer. A directory at the same path is not a blob, so the copy asks nothing
    // about it: it sends no `HeadObject` for the marker object and no listing of the keys below
    // the path. The copy onto the same path writes nothing, so the one request is that head.
    let (storage, requests) = scripted_storage("", |request, _| {
        if request.method == "HEAD" && request.uri.ends_with("/from") {
            Answer::object_head()
        } else {
            Answer::new(500, INTERNAL_ERROR)
        }
    });

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("./from"),
        )
        .await;

    let prefix = namespace_prefix();
    assert_eq!(
        (
            result.map_err(missing_error),
            sent(&requests)
                .iter()
                .map(|request| (request.method.clone(), request.uri.clone()))
                .collect::<Vec<_>>()
        ),
        (
            Ok(()),
            vec![(
                "HEAD".to_string(),
                format!("http://s3.test/custom-data/{prefix}/from")
            )]
        )
    );
}

#[test]
async fn a_copy_onto_the_same_path_gives_the_missing_error_at_the_head_of_the_source() {
    // The head of the key of the source tells that the bucket holds no blob at the path, and
    // that answer is final: a directory at the path holds no blob either. So the copy gives the
    // permanent `BlobMissingError` at that head, and a later request cannot turn it into an
    // error that one more attempt can pass. The script gives an error of the transport to each
    // request after the head, so a copy that asked more would give that error to the guest and
    // the executor would retry a copy whose source is not there.
    let (storage, requests) = scripted_storage("", |request, _| {
        if request.method == "HEAD" && request.uri.ends_with("/from") {
            // A response to a `HEAD` has no body, so the SDK reads its status.
            Answer::new(404, "")
        } else {
            Answer::transport_error(ConnectorError::io("connection reset".into()))
        }
    });

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("from"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), sent(&requests).len()),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("from")
            })),
            1
        )
    );
}

#[test]
async fn copy_names_the_source_path_as_the_guest_wrote_it() {
    // A guest picks the source container name and the source object name, so the guest writes
    // the path of the source. `./from` and `from` are two forms of one path, and the backend
    // normalizes the path before it makes the key of the object. The `BlobMissingError` names
    // the path as the guest wrote it, as each `BlobNameError` does, because the guest reads the
    // message.
    //
    // The copy onto the same path reads the source and sends no `CopyObject`; the copy onto
    // another path sends one. Each gives the error, and each names `./from`.
    let (storage, _) = scripted_storage("", |request, _| {
        if request.method == "HEAD" {
            // A response to a `HEAD` has no body, so the SDK reads its status.
            Answer::new(404, "")
        } else if request.is_list_objects() {
            Answer::new(200, list_page(&[], None))
        } else {
            Answer::new(404, NO_SUCH_KEY)
        }
    });

    let onto_the_same_path = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("./from"),
            Path::new("from"),
        )
        .await;
    let onto_another_path = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("./from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (
            onto_the_same_path.map_err(missing_error),
            onto_another_path.map_err(missing_error)
        ),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("./from")
            })),
            Err(Some(BlobMissingError {
                path: PathBuf::from("./from")
            }))
        )
    );
}

#[test]
async fn copy_reads_the_code_of_the_error_and_not_the_status_of_the_response() {
    // A `CopyObject` can get an error in a response with the status 200: the SDK reads the body
    // of such a response, sees the `Error` element and makes the error of it
    // (`CopyObjectResponseDeserializer` in `aws_sdk_s3::operation::copy_object`, and "Response
    // and special errors" in the S3 API reference of `CopyObject`). The backend reads the code
    // of the error out of its metadata, so the status of the response does not change what the
    // copy gives.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, NO_SUCH_KEY));

    let result = storage
        .copy(
            "test",
            "copy",
            namespace(),
            Path::new("from"),
            Path::new("to"),
        )
        .await;

    assert_eq!(
        (result.map_err(missing_error), copy_requests(&requests)),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("from")
            })),
            one_copy_request("from", "to")
        )
    );
}

#[test]
async fn copy_keeps_a_source_that_is_not_there_out_of_the_error_log() {
    // The missing source key is not retriable, so that copy sends 1 request. The copy that gets
    // a server error is the control. The blob storage sends 3 requests for it: the first 2
    // record a warning, which is not in the error log, and the last records an error and counts
    // a failure. A missing key of a `GetObject` and of a `HeadObject` has the same policy: the
    // guest picks the name, S3 did the work of the request, and the error goes to the guest.
    //
    // The source key of a copy is in the `x-amz-copy-source` header, and the target key is in
    // the URI, so the script reads the header to find which copy the request is.
    let (storage, requests) = scripted_storage("", |request, _| {
        if request
            .copy_source
            .as_deref()
            .is_some_and(|source| source.ends_with("missing"))
        {
            Answer::new(404, NO_SUCH_KEY)
        } else {
            Answer::new(500, INTERNAL_ERROR)
        }
    });
    let ops = ["copy-404", "copy-500"];
    let copy = |from: &'static str, op_label: &'static str| {
        storage.copy(
            "test",
            op_label,
            namespace(),
            Path::new(from),
            Path::new("to"),
        )
    };
    let failures_before = ops.map(external_call_failures);

    let ((missing, failing), errors) = with_error_log(async {
        (
            copy("missing", ops[0]).await.map_err(missing_error),
            copy("failing", ops[1]).await.map_err(missing_error),
        )
    })
    .await;
    let failures = ops
        .map(external_call_failures)
        .iter()
        .zip(failures_before)
        .map(|(after, before)| after - before)
        .collect::<Vec<_>>();

    assert_eq!(
        (missing, failing, errors, failures, sent(&requests).len()),
        (
            Err(Some(BlobMissingError {
                path: PathBuf::from("missing")
            })),
            Err(None),
            vec![ops[1].to_string()],
            vec![0.0, 1.0],
            4
        )
    );
}

/// The bodies a fake S3 received, and the status it sends for each `PUT`.
#[derive(Clone)]
struct PutServerState {
    bodies: Arc<Mutex<Vec<Bytes>>>,
    statuses: Arc<Mutex<Vec<ServerStatus>>>,
}

async fn handle_put(State(state): State<PutServerState>, body: Bytes) -> Response<Body> {
    state.bodies.lock().unwrap().push(body);
    let status = state.statuses.lock().unwrap().remove(0);
    let body = if status.is_success() {
        Body::empty()
    } else {
        Body::from(
            "<Error><Code>ForcedFailure</Code><Message>forced test failure</Message></Error>",
        )
    };
    Response::builder()
        .status(status)
        .header("content-type", "application/xml")
        .body(body)
        .unwrap()
}

/// Makes a blob storage that talks to a server that sends the next status for each `PUT`.
///
/// The SDK's own retries are off, so each request the server sees is one Golem retry.
async fn put_server_storage(
    statuses: Vec<ServerStatus>,
) -> (
    S3BlobStorage,
    Arc<Mutex<Vec<Bytes>>>,
    tokio::task::JoinHandle<()>,
) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let state = PutServerState {
        bodies: bodies.clone(),
        statuses: Arc::new(Mutex::new(statuses)),
    };
    let app = Router::new().fallback(put(handle_put)).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut config = S3BlobStorageConfig {
        aws_endpoint_url: Some(endpoint.clone()),
        aws_credentials: Some(S3BlobStorageCredentialsConfig::new(
            "test-access-key",
            "test-secret-key",
            "test",
        )),
        aws_path_style: Some(true),
        ..Default::default()
    };
    config.retries.max_attempts = 3;
    config.retries.min_delay = Duration::ZERO;
    config.retries.max_delay = Duration::ZERO;
    config.retries.multiplier = 1.0;
    config.retries.max_jitter_factor = None;

    let sdk_config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(config.region.clone()))
        .credentials_provider(Credentials::new(
            "test-access-key",
            "test-secret-key",
            None,
            None,
            "test",
        ))
        .endpoint_url(endpoint)
        .force_path_style(true)
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .retry_config(RetryConfig::standard().with_max_attempts(1))
        .build();

    (
        S3BlobStorage::with_sdk_config(config, sdk_config),
        bodies,
        server,
    )
}

#[test]
#[timeout("10s")]
async fn put_raw_golem_retries_preserve_nonempty_payload() {
    let (storage, bodies, server) = put_server_storage(vec![
        ServerStatus::INTERNAL_SERVER_ERROR,
        ServerStatus::INTERNAL_SERVER_ERROR,
        ServerStatus::OK,
    ])
    .await;
    let data = b"payload that must survive every Golem retry";

    let result = storage
        .put_raw(
            "test",
            "put_raw",
            BlobStorageNamespace::CustomStorage {
                environment_id: EnvironmentId::new(),
            },
            Path::new("object"),
            data,
        )
        .await;
    server.abort();

    result.unwrap();
    assert_eq!(
        bodies.lock().unwrap().as_slice(),
        [
            Bytes::from_static(data),
            Bytes::from_static(data),
            Bytes::from_static(data),
        ]
    );
}

#[test]
#[timeout("10s")]
async fn put_raw_golem_retries_preserve_empty_payload_and_final_error() {
    let (storage, bodies, server) = put_server_storage(vec![
        ServerStatus::INTERNAL_SERVER_ERROR,
        ServerStatus::INTERNAL_SERVER_ERROR,
        ServerStatus::INTERNAL_SERVER_ERROR,
    ])
    .await;

    let error = storage
        .put_raw(
            "test",
            "put_raw",
            BlobStorageNamespace::CustomStorage {
                environment_id: EnvironmentId::new(),
            },
            Path::new("object"),
            &[],
        )
        .await
        .unwrap_err();
    server.abort();

    assert!(format!("{error:#}").contains("forced test failure"));
    assert_eq!(
        bodies.lock().unwrap().as_slice(),
        [Bytes::new(), Bytes::new(), Bytes::new()]
    );
}

#[test]
async fn archive_reservation_is_never_retried_and_upload_requires_its_etag() {
    let (storage, requests) = scripted_storage_with(
        RetryConfig::standard().with_max_attempts(3),
        3,
        "",
        |request, _| {
            if request.body == "lost-reply" {
                return Answer::new(500, INTERNAL_ERROR);
            }
            if request.if_none_match.is_some() {
                Answer::new(200, "").with_etag("\"reservation\"")
            } else if request.body == "before-delete" {
                Answer::new(200, "")
            } else if request.body == "after-delete" {
                Answer::new(404, NO_SUCH_KEY)
            } else {
                Answer::new(412, PRECONDITION_FAILED)
            }
        },
    );
    let ns = BlobStorageNamespace::CompressedOplog {
        environment_id: EnvironmentId(Uuid::nil()),
        type_tag: 7,
        agent_mode: golem_common::model::agent::AgentMode::Durable,
        level: 0,
    };
    let path = Path::new("chunk");
    let storage: &dyn BlobStorage = &storage;
    assert!(
        storage
            .reserve_archive_chunk_once(&namespace(), path, b"invalid")
            .await
            .is_err()
    );
    assert!(
        storage
            .replace_archive_chunk_reservation(&namespace(), path, "\"reservation\"", b"invalid")
            .await
            .is_err()
    );
    for etag in ["*", "\"\"", "W/\"weak\"", "\"first\", \"second\""] {
        assert!(
            storage
                .replace_archive_chunk_reservation(&ns, path, etag, b"chunk")
                .await
                .is_err()
        );
    }
    assert!(
        storage
            .reserve_archive_chunk_once(&ns, Path::new("uncertain"), b"lost-reply")
            .await
            .is_err()
    );
    let etag = storage
        .reserve_archive_chunk_once(&ns, path, b"placeholder")
        .await
        .unwrap();
    assert_eq!(etag, "\"reservation\"");
    assert!(
        storage
            .replace_archive_chunk_reservation(&ns, path, &etag, b"before-delete")
            .await
            .unwrap()
    );
    assert!(
        !storage
            .replace_archive_chunk_reservation(&ns, path, &etag, b"after-delete")
            .await
            .unwrap()
    );
    assert!(
        !storage
            .replace_archive_chunk_reservation(&ns, path, &etag, b"superseded")
            .await
            .unwrap()
    );
    assert!(
        storage
            .replace_archive_chunk_reservation(&ns, path, &etag, b"lost-reply")
            .await
            .is_err()
    );

    let requests = sent(&requests);
    assert_eq!(requests.len(), 6);
    for request in &requests[..2] {
        assert_eq!(request.if_none_match.as_deref(), Some("*"));
        assert_eq!(request.if_match, None);
    }
    for request in &requests[2..] {
        assert_eq!(request.if_match.as_deref(), Some(etag.as_str()));
        assert_eq!(request.if_none_match, None);
    }
}

/// The empty validator reads the key and replaces it with `If-Match` on the ETag it read, only
/// while the key holds zero bytes. A landed chunk or a missing key gets no write.
#[test]
async fn an_empty_validator_replaces_only_a_zero_byte_reservation() {
    let (storage, requests) = scripted_storage_with(
        RetryConfig::standard().with_max_attempts(1),
        1,
        "",
        |request, _| match (
            request.method.as_str(),
            request
                .uri
                .split('?')
                .next()
                .and_then(|path| path.rsplit('/').next()),
        ) {
            ("HEAD", Some("pending")) => Answer {
                content_length: Some(0),
                ..Answer::new(200, "").with_etag("\"empty\"")
            },
            ("HEAD", Some("landed")) => Answer {
                content_length: Some(5),
                ..Answer::new(200, "").with_etag("\"chunk\"")
            },
            ("HEAD", _) => Answer::new(404, ""),
            ("PUT", Some("pending")) => Answer::new(200, "").with_etag("\"killed\""),
            _ => Answer::new(500, INTERNAL_ERROR),
        },
    );
    let ns = BlobStorageNamespace::CompressedOplog {
        environment_id: EnvironmentId(Uuid::nil()),
        type_tag: 7,
        agent_mode: golem_common::model::agent::AgentMode::Durable,
        level: 0,
    };
    let storage: &dyn BlobStorage = &storage;
    for (key, replaced) in [("pending", true), ("landed", false), ("missing", false)] {
        assert_eq!(
            storage
                .replace_archive_chunk_reservation(&ns, Path::new(key), "", b"k")
                .await
                .unwrap(),
            replaced,
            "{key}"
        );
    }
    let requests = sent(&requests);
    let methods: Vec<_> = requests.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods, ["HEAD", "PUT", "HEAD", "HEAD"]);
    assert_eq!(requests[1].if_match.as_deref(), Some("\"empty\""));
    assert_eq!(requests[1].body, "k");
}

#[test]
async fn archive_write_capability_checks_exact_replacement_on_fresh_signed_keys() {
    let (mut storage, requests) = scripted_storage("objects", |_, index| match index % 5 {
        0 => Answer::new(200, "").with_etag("\"reservation\""),
        1 => Answer::new(200, "").with_etag("\"chunk\""),
        2 => Answer::new(412, PRECONDITION_FAILED),
        3 => Answer::new(204, ""),
        4 if index < 5 => Answer::new(404, NO_SUCH_KEY),
        4 => Answer::new(412, PRECONDITION_FAILED),
        _ => unreachable!(),
    });
    storage.config.namespace_prefixes = true;
    storage
        .config
        .compressed_oplog_buckets
        .push("archive-next".into());

    assert!(storage.check_archive_write_capability(2).await.is_err());
    assert!(sent(&requests).is_empty());
    storage.check_archive_write_capability(1).await.unwrap();
    storage.check_archive_write_capability(1).await.unwrap();

    let requests = sent(&requests);
    assert_eq!(requests.len(), 10);
    for run in requests.as_chunks::<5>().0 {
        let uuid = run[0]
            .object_uri()
            .strip_prefix("http://s3.test/archive-next/objects/compressed_oplog/durable/00000000-0000-0000-0000-000000000000/00000000/1/golem-archive-write-probe-")
            .unwrap();
        Uuid::parse_str(uuid).unwrap();
        assert_eq!(run[0].body, format!("golem-archive-write-probe-{uuid}"));
        assert_eq!(run[0].method, "PUT");
        assert_eq!(run[0].if_match, None);
        assert_eq!(run[0].if_none_match.as_deref(), Some("*"));
        for (index, body) in [(1, "current"), (2, "stale"), (4, "deleted")] {
            assert_eq!(run[index].method, "PUT");
            assert_eq!(run[index].if_match.as_deref(), Some("\"reservation\""));
            assert_eq!(run[index].if_none_match, None);
            assert_eq!(run[index].body, body);
        }
        assert_eq!(run[3].method, "DELETE");
        assert!(
            run.iter()
                .all(|request| request.object_uri() == run[0].object_uri())
        );
        assert!(run.iter().all(|request| request.authorization.is_some()));
    }
    assert_ne!(requests[0].object_uri(), requests[5].object_uri());
}

#[test]
async fn archive_write_capability_rejects_bad_endpoints_and_cleans_up_the_exact_key() {
    for (failed_step, status, body, expected_error) in [
        (
            0,
            500,
            INTERNAL_ERROR,
            "Failed to create the probe reservation",
        ),
        (0, 200, "", "S3 did not return a reservation ETag"),
        (
            1,
            412,
            PRECONDITION_FAILED,
            "S3 refused If-Match with the current ETag",
        ),
        (2, 200, "", "S3 accepted If-Match with a stale ETag"),
        (4, 200, "", "S3 accepted If-Match on a deleted object"),
    ] {
        let (storage, requests) = scripted_storage_with(
            RetryConfig::standard().with_max_attempts(3),
            3,
            "",
            move |_, index| {
                if index == failed_step {
                    return Answer::new(status, body);
                }
                if index == failed_step + 1 {
                    return if failed_step == 4 {
                        Answer::new(403, "<Error><Code>AccessDenied</Code></Error>")
                    } else {
                        Answer::new(204, "")
                    };
                }
                match index {
                    0 => Answer::new(200, "").with_etag("\"reservation\""),
                    1 => Answer::new(200, "").with_etag("\"chunk\""),
                    2 => Answer::new(412, PRECONDITION_FAILED),
                    3 => Answer::new(204, ""),
                    _ => panic!("unexpected request {index}"),
                }
            },
        );
        let error = storage.check_archive_write_capability(0).await.unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(expected_error), "{error}");
        assert_eq!(
            error.contains("Probe cleanup also failed"),
            failed_step == 4
        );
        let requests = sent(&requests);
        assert_eq!(requests.len(), failed_step + 2);
        let cleanup = requests.last().unwrap();
        assert_eq!(cleanup.method, "DELETE");
        assert_eq!(cleanup.object_uri(), requests[0].object_uri());
    }
}

#[test]
async fn put_raw_if_absent_sends_if_none_match_and_writes_where_the_key_has_no_object() {
    // A 200 is the answer of S3 to a conditional write for a key that has no object. Without
    // the header, S3 writes over an object that is there, so the header is what makes the
    // write conditional.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));

    let result = storage
        .put_raw_if_absent(
            "test",
            "put-if-absent",
            namespace(),
            Path::new("blob"),
            b"x",
        )
        .await
        .unwrap();

    assert_eq!(
        (
            result,
            sent(&requests)
                .iter()
                .map(|request| (request.method.clone(), request.if_none_match.clone()))
                .collect::<Vec<_>>()
        ),
        (
            PutIfAbsent::Written,
            vec![("PUT".to_string(), Some("*".to_string()))]
        )
    );
}

#[test]
async fn put_raw_if_absent_gives_already_exists_for_a_412_after_one_request_and_logs_no_error() {
    // A 412 is the answer and not a failure: the key has an object. The loop sends no second
    // request for it, records no error and counts no failure. The write that gets a server
    // error is the control: it sends 3 requests, records an error and counts a failure.
    let (storage, requests) = scripted_storage("", |request, _| {
        // The URI of a `PutObject` ends with a query, so the script reads the path before it.
        if request
            .uri
            .split('?')
            .next()
            .is_some_and(|path| path.ends_with("/exists"))
        {
            Answer::new(412, PRECONDITION_FAILED)
        } else {
            Answer::new(500, INTERNAL_ERROR)
        }
    });
    let ops = ["put-if-absent-412", "put-if-absent-500"];
    let failures_before = ops.map(external_call_failures);

    let ((exists, failing), errors) = with_error_log(async {
        (
            storage
                .put_raw_if_absent("test", ops[0], namespace(), Path::new("exists"), b"x")
                .await
                .map_err(|error| error.to_string()),
            storage
                .put_raw_if_absent("test", ops[1], namespace(), Path::new("failing"), b"x")
                .await
                .is_err(),
        )
    })
    .await;
    let failures = ops
        .map(external_call_failures)
        .iter()
        .zip(failures_before)
        .map(|(after, before)| after - before)
        .collect::<Vec<_>>();

    assert_eq!(
        (exists, failing, errors, failures, sent(&requests).len()),
        (
            Ok(PutIfAbsent::AlreadyExists),
            true,
            vec![ops[1].to_string()],
            vec![0.0, 1.0],
            4
        )
    );
}

#[test]
async fn put_raw_if_absent_sends_a_write_that_a_409_answers_again() {
    // S3 gives a 409 when a request on the same key ran at the same time, for example a delete that
    // finished before the write. Its documentation says that a `PutObject` can go again after it.
    // The status rule of `put_raw` stops at a 4xx. So this is the one answer that the conditional
    // write treats in another way.
    let (storage, requests) = scripted_storage("", |_, earlier| match earlier {
        0 => Answer::new(409, CONDITIONAL_REQUEST_CONFLICT),
        _ => Answer::new(200, ""),
    });

    let result = storage
        .put_raw_if_absent(
            "test",
            "put-if-absent",
            namespace(),
            Path::new("blob"),
            b"x",
        )
        .await
        .unwrap();

    assert_eq!((result, sent(&requests).len()), (PutIfAbsent::Written, 2));
}

#[test]
async fn put_raw_if_absent_after_a_lost_response_can_find_its_own_object() {
    // The first attempt reaches S3 and writes the object, but its response does not arrive.
    // The transport gives an error, which keeps the loop, and the second attempt finds the
    // object of the first. The call gives `AlreadyExists`, although it wrote the object, as the
    // documentation of the method says.
    let (storage, requests) = scripted_storage("", |_, earlier| match earlier {
        0 => Answer::transport_error(ConnectorError::io("connection reset".into())),
        _ => Answer::new(412, PRECONDITION_FAILED),
    });

    let result = storage
        .put_raw_if_absent(
            "test",
            "put-if-absent",
            namespace(),
            Path::new("blob"),
            b"x",
        )
        .await
        .unwrap();

    assert_eq!(
        (result, sent(&requests).len()),
        (PutIfAbsent::AlreadyExists, 2)
    );
}

#[test]
async fn put_raw_if_absent_stops_at_a_fault_of_the_request() {
    // The conditional write keeps the rule of `put_raw` for every answer other than a 409. A 4xx
    // that reports a fault of the request gets the same answer again, so the loop stops.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(400, ENTITY_TOO_LARGE));

    let result = storage
        .put_raw_if_absent(
            "test",
            "put-if-absent",
            namespace(),
            Path::new("blob"),
            b"x",
        )
        .await;

    assert_eq!((result.is_err(), sent(&requests).len()), (true, 1));
}

#[test]
async fn put_raw_if_absent_gives_an_error_for_a_503_after_every_attempt() {
    // A 503 says that the server did not take the write. It is neither `Written` nor
    // `AlreadyExists`: the SDK sends no request again, so the retry loop makes its 3 attempts and
    // the caller gets the error, which is transient. S3 gives `ServiceUnavailable` and
    // `SlowDown` with the status 503, and MinIO gives `SlowDownRead` with it as well.
    let mut outcomes = Vec::new();
    for code in ["ServiceUnavailable", "SlowDown", "SlowDownRead"] {
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>{code}</Code><Message>Please reduce your request rate.</Message></Error>"#
        );
        let (storage, requests) = scripted_storage("", move |_, _| Answer::new(503, body.clone()));

        let result = storage
            .put_raw_if_absent(
                "test",
                "put-if-absent",
                namespace(),
                Path::new("blob"),
                b"x",
            )
            .await;

        outcomes.push((code, result.is_err(), sent(&requests).len()));
    }

    assert_eq!(
        outcomes,
        vec![
            ("ServiceUnavailable", true, 3),
            ("SlowDown", true, 3),
            ("SlowDownRead", true, 3),
        ]
    );
}

#[test]
async fn put_raw_if_absent_rejects_a_name_that_breaks_a_rule_without_a_request() {
    // The key of `namespace()` in a storage without an object prefix is the 36 bytes of the
    // nil UUID, `/`, and the name. The last name has 988 bytes, so its key has 1025. A root
    // path is a directory that names no blob.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let names = [
        "a\0b".to_string(),
        "a/ .. /b".to_string(),
        "dir/__dir_marker".to_string(),
        "a".repeat(988),
        "./".to_string(),
    ];

    let errors = futures::stream::iter(&names)
        .then(|name| async {
            storage
                .put_raw_if_absent("test", "put-if-absent", namespace(), Path::new(name), b"x")
                .await
                .map_err(name_error)
        })
        .collect::<Vec<_>>()
        .await;

    assert_eq!(
        (errors, sent(&requests).len()),
        (
            vec![
                Err(Some(BlobNameError::NulByte)),
                Err(Some(BlobNameError::DotSegment {
                    segment: " .. ".to_string()
                })),
                Err(Some(BlobNameError::Reserved {
                    marker: "__dir_marker"
                })),
                Err(Some(BlobNameError::TooLong {
                    length: 1025,
                    max: 1024
                })),
                Err(Some(BlobNameError::NoName {
                    path: PathBuf::from("")
                })),
            ],
            0
        )
    );
}

#[test]
async fn a_filesystem_snapshot_blob_goes_to_its_own_bucket_and_to_the_key_of_its_incarnation() {
    // The key holds the agent path segment, the text of the agent ID. The path style of the
    // client puts the bucket first in the URI.
    let agent_id = golem_common::model::AgentId::from_parts(7, 1);
    let fingerprint = Uuid::from_u128(7);
    let namespace = BlobStorageNamespace::FilesystemSnapshots {
        environment_id: EnvironmentId(Uuid::nil()),
        agent_id,
        fingerprint: AgentFingerprint(fingerprint),
    };
    let segment = agent_path_segment(&agent_id);
    let (plain, plain_requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let (prefixed, prefixed_requests) = scripted_storage("prefix", |_, _| Answer::new(200, ""));

    plain
        .put_raw(
            "test",
            "put-raw",
            namespace.clone(),
            Path::new("config"),
            b"x",
        )
        .await
        .unwrap();
    prefixed
        .put_raw("test", "put-raw", namespace, Path::new("config"), b"x")
        .await
        .unwrap();

    assert_eq!(
        (
            request_paths(&plain_requests),
            request_paths(&prefixed_requests)
        ),
        (
            vec![format!(
                "/filesystem-snapshots/{}/{segment}/{fingerprint}/config",
                Uuid::nil()
            )],
            vec![format!(
                "/filesystem-snapshots/prefix/{}/{segment}/{fingerprint}/config",
                Uuid::nil()
            )]
        )
    );
}

#[test]
async fn an_oplog_payload_goes_to_the_key_of_its_agent_path_segment() {
    // The key holds the agent path segment, the text of the agent ID. The path style of the
    // client puts the bucket first in the URI.
    let agent_id = golem_common::model::AgentId::from_parts(7, 1);
    let namespace = BlobStorageNamespace::OplogPayload {
        environment_id: EnvironmentId(Uuid::nil()),
        agent_id,
        agent_mode: AgentMode::Durable,
    };
    let segment = agent_path_segment(&agent_id);
    let (plain, plain_requests) = scripted_storage("", |_, _| Answer::new(200, ""));
    let (prefixed, prefixed_requests) = scripted_storage("prefix", |_, _| Answer::new(200, ""));

    let written = (
        plain
            .put_raw(
                "test",
                "put-raw",
                namespace.clone(),
                Path::new("payload"),
                b"x",
            )
            .await
            .map_err(|error| error.to_string()),
        prefixed
            .put_raw("test", "put-raw", namespace, Path::new("payload"), b"x")
            .await
            .map_err(|error| error.to_string()),
    );

    assert_eq!(
        (
            written,
            request_paths(&plain_requests),
            request_paths(&prefixed_requests)
        ),
        (
            (Ok(()), Ok(())),
            vec![format!(
                "/oplog-payload/durable/{}/{segment}/payload",
                Uuid::nil()
            )],
            vec![format!(
                "/oplog-payload/prefix/durable/{}/{segment}/payload",
                Uuid::nil()
            )]
        )
    );
}

/// The environment, the type tag, the agent and the incarnation of the namespaces of the layout
/// tests.
fn layout_ids() -> (EnvironmentId, u32, AgentId, AgentFingerprint) {
    (
        EnvironmentId(Uuid::from_u128(1)),
        7,
        golem_common::model::AgentId::from_parts(7, 2),
        AgentFingerprint(Uuid::from_u128(3)),
    )
}

/// One namespace of each kind, and the namespaces that differ from one of them only in the agent
/// mode or in the level, all in one environment. Without namespace prefixes, the levels of a
/// compressed oplog share a key prefix, and the namespaces of an environment id share it too.
fn layout_namespaces() -> Vec<BlobStorageNamespace> {
    let (environment_id, type_tag, agent_id, fingerprint) = layout_ids();
    let mut namespaces = vec![
        BlobStorageNamespace::CompilationCache,
        BlobStorageNamespace::CustomStorage { environment_id },
        BlobStorageNamespace::InitialAgentFiles { environment_id },
        BlobStorageNamespace::ComponentUploads {
            account_id: golem_common::model::account::AccountId(environment_id.0),
        },
        BlobStorageNamespace::FilesystemSnapshots {
            environment_id,
            agent_id,
            fingerprint,
        },
    ];
    for agent_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        namespaces.push(BlobStorageNamespace::OplogPayload {
            environment_id,
            agent_id,
            agent_mode,
        });
        for level in [0, 1] {
            namespaces.push(BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag,
                agent_mode,
                level,
            });
        }
    }
    namespaces
}

/// Gives the path of the request that writes the blob `blob` in each of the namespaces of
/// `layout_namespaces`, in that order. The path style of the client puts the bucket first.
async fn layout_request_paths(
    object_prefix: &str,
    configure: impl Fn(&mut S3BlobStorageConfig),
) -> Vec<String> {
    let (mut storage, requests) = scripted_storage(object_prefix, |_, _| Answer::new(200, ""));
    storage.config.compressed_oplog_buckets =
        vec!["oplog-archive-1".to_string(), "oplog-archive-2".to_string()];
    configure(&mut storage.config);
    for namespace in layout_namespaces() {
        storage
            .put_raw("test", "put-raw", namespace, Path::new("blob"), b"x")
            .await
            .unwrap();
    }
    request_paths(&requests)
}

/// Gives the key prefix of each of the namespaces of `layout_namespaces`, in that order.
fn layout_prefixes(namespace_prefixes: bool) -> Vec<String> {
    let (mut storage, _) = scripted_storage("", |_, _| Answer::new(200, ""));
    storage.config.namespace_prefixes = namespace_prefixes;
    layout_namespaces()
        .iter()
        .map(|namespace| storage.prefix_of(namespace))
        .collect()
}

fn one_bucket_with_namespace_prefixes(config: &mut S3BlobStorageConfig) {
    let bucket = "golem".to_string();
    config.namespace_prefixes = true;
    config.compilation_cache_bucket = bucket.clone();
    config.custom_data_bucket = bucket.clone();
    config.oplog_payload_bucket = bucket.clone();
    config.compressed_oplog_buckets = vec![bucket.clone(), bucket.clone()];
    config.initial_agent_files_bucket = bucket.clone();
    config.components_bucket = bucket.clone();
    config.filesystem_snapshots_bucket = bucket;
}

#[test]
async fn without_namespace_prefixes_each_namespace_has_the_keys_of_its_own_bucket() {
    let (environment_id, _, agent_id, fingerprint) = layout_ids();
    let fingerprint = fingerprint.0;
    let agent = agent_path_segment(&agent_id);
    let expected = |prefix: &str| {
        let expected = [
            format!("/golem-compiled-components/{prefix}compilation_cache/blob"),
            format!("/custom-data/{prefix}{environment_id}/blob"),
            format!("/golem-initial-agent-files/{prefix}{environment_id}/blob"),
            format!("/component-store/{prefix}component_uploads/{environment_id}/blob"),
            format!("/filesystem-snapshots/{prefix}{environment_id}/{agent}/{fingerprint}/blob"),
            format!("/oplog-payload/{prefix}durable/{environment_id}/{agent}/blob"),
            format!("/oplog-archive-1/{prefix}durable/{environment_id}/00000007/blob"),
            format!("/oplog-archive-2/{prefix}durable/{environment_id}/00000007/blob"),
            format!("/oplog-payload/{prefix}ephemeral/{environment_id}/{agent}/blob"),
            format!("/oplog-archive-1/{prefix}ephemeral/{environment_id}/00000007/blob"),
            format!("/oplog-archive-2/{prefix}ephemeral/{environment_id}/00000007/blob"),
        ];
        expected.to_vec()
    };

    let plain = layout_request_paths("", |_| {}).await;
    let prefixed = layout_request_paths("prefix", |_| {}).await;

    assert_eq!((plain, prefixed), (expected(""), expected("prefix/")));
}

#[test]
async fn with_namespace_prefixes_each_namespace_is_below_the_segment_of_its_kind() {
    let (environment_id, _, agent_id, fingerprint) = layout_ids();
    let fingerprint = fingerprint.0;
    let agent = agent_path_segment(&agent_id);
    let expected = |prefix: &str| {
        let expected = [
            format!("/golem/{prefix}compilation_cache/blob"),
            format!("/golem/{prefix}custom_data/{environment_id}/blob"),
            format!("/golem/{prefix}initial_agent_files/{environment_id}/blob"),
            format!("/golem/{prefix}component_uploads/{environment_id}/blob"),
            format!(
                "/golem/{prefix}filesystem_snapshots/{environment_id}/{agent}/{fingerprint}/blob"
            ),
            format!("/golem/{prefix}oplog_payload/durable/{environment_id}/{agent}/blob"),
            format!("/golem/{prefix}compressed_oplog/durable/{environment_id}/00000007/0/blob"),
            format!("/golem/{prefix}compressed_oplog/durable/{environment_id}/00000007/1/blob"),
            format!("/golem/{prefix}oplog_payload/ephemeral/{environment_id}/{agent}/blob"),
            format!("/golem/{prefix}compressed_oplog/ephemeral/{environment_id}/00000007/0/blob"),
            format!("/golem/{prefix}compressed_oplog/ephemeral/{environment_id}/00000007/1/blob"),
        ];
        expected.to_vec()
    };

    let plain = layout_request_paths("", one_bucket_with_namespace_prefixes).await;
    let prefixed = layout_request_paths("prefix", one_bucket_with_namespace_prefixes).await;

    assert_eq!((plain, prefixed), (expected(""), expected("prefix/")));
}

#[test]
fn with_namespace_prefixes_no_namespace_is_below_another() {
    // A listing and a delete below a namespace send its key prefix with a `/` at its end. So a
    // namespace can reach the objects of another one in the same bucket when the prefix of the
    // other one, with a `/` at its end, starts with that text.
    let below_another = |prefixes: &[String]| {
        let mut pairs = Vec::new();
        for (index, prefix) in prefixes.iter().enumerate() {
            for (other_index, other) in prefixes.iter().enumerate() {
                if index != other_index && format!("{other}/").starts_with(&format!("{prefix}/")) {
                    pairs.push((prefix.clone(), other.clone()));
                }
            }
        }
        pairs
    };
    let environment = layout_ids().0.to_string();

    let with_prefixes = below_another(&layout_prefixes(true));
    let without_prefixes = below_another(&layout_prefixes(false));

    assert_eq!(with_prefixes, Vec::<(String, String)>::new());
    assert!(
        without_prefixes.contains(&(environment.clone(), environment.clone())),
        "{without_prefixes:?}"
    );
}

#[test]
async fn put_raw_percent_encodes_backslash_in_request_path() {
    // A `\` is a character of a name and not a separator, so the key keeps it, and the client
    // percent-encodes it in the path of the request.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(200, ""));

    storage
        .put_raw(
            "test",
            "put_raw",
            namespace(),
            Path::new(r"photos/animals\cat.png"),
            b"payload",
        )
        .await
        .unwrap();

    assert_eq!(
        request_paths(&requests),
        vec![format!(
            "/custom-data/{}/photos/animals%5Ccat.png",
            namespace_prefix()
        )]
    );
}

#[test]
fn storage_keys_use_contract_separator() {
    let (storage, _) = scripted_storage("root/prefix", |_, _| Answer::new(200, ""));
    let namespace = namespace();
    let key_of = |path: &Path| {
        storage
            .key_of(&namespace, &normalized_blob_path(path).unwrap())
            .unwrap()
    };
    let namespace_root = storage.prefix_of(&namespace);
    let directory_key = key_of(Path::new("photos"));

    assert_eq!(
        (
            namespace_root.clone(),
            key_of(Path::new(r"photos/animals\cat.png")),
            key_of(&join_blob_path("photos", "cat.png").unwrap()),
            key_of(Path::new("photos/")),
            key_of(Path::new("")),
            join_blob_key(&directory_key, "__dir_marker"),
        ),
        (
            format!("root/prefix/{}", namespace_prefix()),
            format!(r"root/prefix/{}/photos/animals\cat.png", namespace_prefix()),
            format!("root/prefix/{}/photos/cat.png", namespace_prefix()),
            directory_key.clone(),
            format!("{namespace_root}/"),
            format!("{directory_key}/__dir_marker"),
        )
    );
    assert_eq!(
        (
            S3BlobStorage::listed_path(
                &namespace_root,
                &directory_key,
                &format!(r"{directory_key}/animals\cat.png"),
            ),
            S3BlobStorage::listed_path(
                &namespace_root,
                &key_of(Path::new("")),
                &format!("{namespace_root}/test-file"),
            ),
            S3BlobStorage::listed_path(
                &namespace_root,
                &key_of(Path::new("")),
                &format!("{directory_key}/__dir_marker"),
            ),
        ),
        (
            Some(PathBuf::from(r"photos/animals\cat.png")),
            Some(PathBuf::from("test-file")),
            Some(PathBuf::from("photos")),
        )
    );
}

#[test]
fn a_content_range_gives_the_range_and_a_size_that_is_a_number() {
    let range = |first, last, total| Some(ContentRange { first, last, total });
    let values = [
        "bytes 7-10/123",
        "bytes 0-0/1",
        "bytes 7-10/*",
        "bytes 7-10/18446744073709551616",
        "bytes 10-7/123",
        "items 7-10/123",
        "bytes 7-10",
        "bytes 7/123",
        "bytes x-10/123",
        "bytes 7-/123",
        "bytes */123",
        "bytes  7-10/123",
        "",
    ];

    assert_eq!(
        values.map(parse_content_range),
        [
            range(7, 10, Some(123)),
            range(0, 0, Some(1)),
            range(7, 10, None),
            range(7, 10, None),
            range(10, 7, Some(123)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ]
    );
}

#[test]
fn range_response_requires_exact_selection_and_total_size() {
    assert_eq!(
        ranged_object_size(Some("bytes 7-10/123"), 7, 10).unwrap(),
        123
    );
    for invalid in [
        None,
        Some("bytes 0-122/123"),
        Some("bytes 7-9/123"),
        Some("bytes 7-10/*"),
        Some("bytes 7-10/10"),
        Some("items 7-10/123"),
        Some("bytes 7-10/18446744073709551616"),
    ] {
        assert!(ranged_object_size(invalid, 7, 10).is_err(), "{invalid:?}");
    }
}

/// Gives the kind of the error of a read of `get_stream`, and the number of requests that the
/// read sent, for the answer `answer` to each request.
async fn get_stream_failure(answer: fn() -> Answer) -> (Option<BlobFailure>, usize) {
    let (storage, requests) = scripted_storage("", move |_, _| answer());
    let result = storage
        .get_stream("test", "get-stream", namespace(), Path::new("blob"))
        .await;
    (
        result.err().map(|error| BlobFailure::of(&error)),
        sent(&requests).len(),
    )
}

#[test]
async fn a_read_that_s3_refuses_gives_a_refused_error_and_sends_one_request() {
    // A 4xx answer to a `GetObject` of a key that the backend built tells that the storage
    // refuses the executor, and only an operator of the storage can change that. The backend
    // gives a `BlobRefusedError` and does not send the request again. `NoSuchKey` is not a
    // refusal: the read gives `Ok(None)` for it.
    assert_eq!(
        [
            get_stream_failure(|| Answer::new(403, ACCESS_DENIED)).await,
            get_stream_failure(|| Answer::new(404, NO_SUCH_BUCKET)).await,
            get_stream_failure(|| Answer::new(400, INVALID_REQUEST)).await,
        ],
        [
            (Some(BlobFailure::Refused(BlobRefusal::AccessDenied)), 1),
            (Some(BlobFailure::Refused(BlobRefusal::NoSuchBucket)), 1),
            (
                Some(BlobFailure::Refused(BlobRefusal::ClientError {
                    status: 400
                })),
                1
            ),
        ]
    );
}

#[test]
async fn a_head_that_s3_refuses_gives_a_refused_error_and_sends_one_request() {
    // A response to a `HEAD` has no body, so the SDK reads its status: a 403 is a refusal.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(403, ""));

    let result = storage
        .get_metadata("test", "get-metadata", namespace(), Path::new("blob"))
        .await;

    assert_eq!(
        (
            result.err().map(|error| BlobFailure::of(&error)),
            sent(&requests).len()
        ),
        (Some(BlobFailure::Refused(BlobRefusal::AccessDenied)), 1)
    );
}

#[test]
async fn a_head_keeps_the_retry_of_a_server_error() {
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(500, ""));

    let result = storage
        .get_metadata("test", "get-metadata", namespace(), Path::new("blob"))
        .await;

    assert_eq!(
        (
            result.err().map(|error| BlobFailure::of(&error)),
            sent(&requests).len()
        ),
        (Some(BlobFailure::Transient), 3)
    );
}

#[test]
async fn a_416_to_a_range_read_is_not_a_refusal() {
    // A 416 says that the range is not in the object. It is an answer about the read, not a
    // refusal of the executor, so `read_refusal` leaves it out.
    let (storage, requests) = scripted_storage("", |_, _| Answer::new(416, INVALID_RANGE));

    let result = storage
        .get_range_stream(
            "test",
            "get-range-stream",
            namespace(),
            Path::new("blob"),
            0,
            2,
        )
        .await;

    assert_eq!(
        (
            result.err().map(|error| BlobFailure::of(&error)),
            sent(&requests).len()
        ),
        (Some(BlobFailure::Transient), 1)
    );
}

/// Gives the failure of a listing, an existence check and a listing below a path of a storage
/// that answers each `ListObjectsV2` with `answer` and each `HEAD` with a 404, and the number of
/// `ListObjectsV2` requests that each call sends.
async fn listing_failures(answer: fn() -> Answer) -> [(Option<BlobFailure>, usize); 3] {
    let script = move |request: &SentRequest, _: usize| {
        if request.method == "HEAD" {
            Answer::new(404, "")
        } else {
            answer()
        }
    };
    let failure = |error: anyhow::Error| BlobFailure::of(&error);
    let listings = |requests: &SentRequests| {
        sent(requests)
            .iter()
            .filter(|request| request.is_list_objects())
            .count()
    };

    let (storage, requests) = scripted_storage("", script);
    let list_dir = storage
        .list_dir("test", "list-dir", namespace(), Path::new("dir"))
        .await
        .err()
        .map(failure);
    let list_dir = (list_dir, listings(&requests));

    let (storage, requests) = scripted_storage("", script);
    let exists = storage
        .exists("test", "exists", namespace(), Path::new("dir"))
        .await
        .err()
        .map(failure);
    let exists = (exists, listings(&requests));

    let (storage, requests) = scripted_storage("", script);
    let below = storage
        .list_blobs_below("test", "list-blobs-below", namespace(), Path::new("dir"))
        .await
        .err()
        .map(failure);
    [list_dir, exists, (below, listings(&requests))]
}

#[test]
async fn a_listing_that_s3_refuses_gives_a_refused_error_and_sends_one_request() {
    // A listing sends a prefix that the backend built, so a refusal of it is a refusal of the
    // executor, as for a read. A 500 keeps its retry.
    assert_eq!(
        [
            listing_failures(|| Answer::new(403, ACCESS_DENIED)).await,
            listing_failures(|| Answer::new(404, NO_SUCH_BUCKET)).await,
            listing_failures(|| Answer::new(500, INTERNAL_ERROR)).await,
        ],
        [
            [(Some(BlobFailure::Refused(BlobRefusal::AccessDenied)), 1); 3],
            [(Some(BlobFailure::Refused(BlobRefusal::NoSuchBucket)), 1); 3],
            [(Some(BlobFailure::Transient), 3); 3],
        ]
    );
}

#[test]
async fn a_read_keeps_the_retry_of_an_answer_that_asks_for_one_more_attempt() {
    // 408 and 429 ask the client to send the request again, and so does a code of
    // `RETRIABLE_SERVICE_ERROR_CODES` with another 4xx. Each of them stays transient, and the
    // storage sends 3 requests for it.
    assert_eq!(
        [
            get_stream_failure(|| Answer::new(408, "")).await,
            get_stream_failure(|| Answer::new(429, SLOW_DOWN)).await,
            get_stream_failure(|| Answer::new(400, REQUEST_TIMEOUT)).await,
            get_stream_failure(|| Answer::new(500, INTERNAL_ERROR)).await,
        ],
        [(Some(BlobFailure::Transient), 3); 4]
    );
}
