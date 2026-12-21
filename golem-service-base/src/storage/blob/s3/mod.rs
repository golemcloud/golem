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

use crate::config::S3BlobStorageConfig;
use crate::replayable_stream::ErasedReplayableStream;
use crate::storage::blob::{
    BLOB_STREAM_CHUNK_SIZE, BlobListCursor, BlobListPage, BlobMetadata, BlobNameError,
    BlobRangeError, BlobRangeStream, BlobRefusal, BlobRefusedError, BlobStorage,
    BlobStorageBackend, BlobStorageNamespace, DIR_MARKER, ExistsResult, ListedBlob,
    NormalizedBlobPath, PutIfAbsent, agent_path_segment, blob_positions, check_blob_name,
    join_blob_key, namespace_segments, normalized_blob_path, validate_range,
};
use anyhow::{Context, Error, anyhow, ensure};
use async_trait::async_trait;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::config::interceptors::BeforeDeserializationInterceptorContextRef;
use aws_sdk_s3::config::{
    BehaviorVersion, ConfigBag, Credentials, Intercept, Region, RequestChecksumCalculation,
    RuntimeComponents,
};
use aws_sdk_s3::error::{BoxError, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::copy_object::CopyObjectError;
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::get_object::GetObjectError::NoSuchKey;
use aws_sdk_s3::operation::head_object::{HeadObjectError, HeadObjectOutput};
use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error;
use aws_sdk_s3::operation::put_object::PutObjectError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{Delete, Object, ObjectIdentifier};
use aws_smithy_runtime_api::client::auth::AuthSchemeId;
use aws_smithy_runtime_api::client::retries::ErrorKind;
use bytes::{Buf, Bytes};
use futures::stream::BoxStream;
use futures::{Stream, TryFutureExt, TryStreamExt};
use golem_common::model::Timestamp;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_service_support::retries::with_retries_customized;
use http_body::SizeHint;
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::info;
use uuid::Uuid;

/// The largest number of keys that S3 accepts in one `DeleteObjects` request.
const MAX_KEYS_PER_DELETE_OBJECTS: usize = 1_000;

/// The backend uses the body of a response with this HTTP status, and without a
/// `Content-Range`, as the full object, unless its `Content-Length` shows that `end` is not in
/// the object (`response_body`). RFC 9110 lets a server ignore the range and give this
/// response (sections 14.2 and 15.5.17).
const HTTP_OK: u16 = 200;

/// A response with this HTTP status tells the backend that the range has no byte in the
/// object (RFC 9110, section 15.5.17). `get_raw_slice` gives a `BlobRangeError` for it.
const RANGE_NOT_SATISFIABLE: u16 = 416;

/// The first HTTP status of a response that reports a fault of the request (RFC 9110, section
/// 15.5), and the first of a response that reports a fault of the server (section 15.6).
///
/// A server tells a client with a 4xx that the request is the fault, so the same request gets
/// the same answer. [`refusal_of`] reads the range between the two as permanent.
const CLIENT_ERROR: u16 = 400;
const SERVER_ERROR: u16 = 500;

/// A response with this HTTP status tells the backend that the credentials of the client cannot do
/// the request (RFC 9110, section 15.5.4). A read gives [`BlobRefusal::AccessDenied`] for it.
const FORBIDDEN: u16 = 403;

/// A response with this HTTP status tells the backend that the key already has an object. It is
/// the answer to a write with `If-None-Match: *` for a key that has an object (RFC 9110, section
/// 15.5.13). `put_raw_if_absent` gives `PutIfAbsent::AlreadyExists` for it.
const PRECONDITION_FAILED: u16 = 412;

/// This HTTP status answers a write with `If-None-Match: *` when a request on the same key ran at
/// the same time. RFC 9110 defines it in section 15.5.10. S3 gives it when a delete of the key
/// finishes before the write. The S3 documentation of conditional writes says that the client can
/// send a `PutObject` again after it.
const CONFLICT: u16 = 409;

/// The 4xx statuses that ask the client to send the request again: the server did not get the
/// request in time (RFC 9110, section 15.5.9), or the client sent too many requests (RFC 6585,
/// section 4). Neither says that the request itself is the fault.
const RETRIABLE_CLIENT_ERROR_STATUSES: [u16; 2] = [408, 429];

/// The codes of an error of the service that the backend sends again, whatever the status of
/// the response is.
///
/// The list holds every code of `TRANSIENT_ERRORS` and of `THROTTLING_ERRORS` in
/// `aws_runtime::retries::classifiers`, which are the codes that the SDK itself sends again,
/// the code that the `PutObject` classifier of the SDK adds to `TRANSIENT_ERRORS`, and the
/// codes of the back-pressure of MinIO. The backend keeps every one of them retriable so that
/// it never stops at an error that the SDK would send again. S3 gives `RequestTimeout`
/// with the status 400 and a service behind the same API can give a throttling code with
/// another 4xx, so the status alone would make a permanent error of an answer that asks for one
/// more attempt. MinIO gives its own back-pressure codes (`SlowDownRead`, `SlowDownWrite`,
/// `ServerBusy` and `RequestTimeout`) with the status 503 (`cmd/api-errors.go`), which is
/// retriable by its status.
///
/// `InternalError` is the code that the `PutObject` classifier adds, and the SDK sends the
/// request again for it, so the backend does too. S3 gives the code with the status 500, and it
/// gives the code in the body of a response with the status 200 as well, and
/// `is_permanent_put_object_error` keeps the loop for either status without this list. The
/// answer that this list covers is a 4xx of a service behind the S3 API that carries the code.
///
/// The codes of the SDK are a copy, because `aws-runtime` is the runtime support of the SDK and
/// says that nothing uses it directly. The crate is a dev dependency, and
/// `the_retriable_codes_hold_every_code_that_the_sdk_sends_again` holds this list against the
/// two constants, so a code that the SDK adds to either constant cannot go missing here without
/// notice. The code that the classifier of one operation adds is not in a constant, and no test
/// holds this list against it: a reader who wants to check it reads the retry classifiers that
/// `RuntimePlugin for PutObject` builds in the generated `aws-sdk-s3` source
/// `src/operation/put_object.rs`.
const RETRIABLE_SERVICE_ERROR_CODES: [&str; 20] = [
    // `TRANSIENT_ERRORS`.
    "RequestTimeout",
    "RequestTimeoutException",
    // The code that the `PutObject` classifier of the SDK adds to `TRANSIENT_ERRORS`.
    "InternalError",
    // `THROTTLING_ERRORS`.
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottledException",
    "TooManyRequestsException",
    "ProvisionedThroughputExceededException",
    "TransactionInProgressException",
    "RequestLimitExceeded",
    "BandwidthLimitExceeded",
    "LimitExceededException",
    "RequestThrottled",
    "SlowDown",
    "PriorRequestNotComplete",
    "EC2ThrottledException",
    // The back-pressure of MinIO.
    "ServerBusy",
    "SlowDownRead",
    "SlowDownWrite",
];

/// The code that S3 gives in the body of the error of a key that is not there.
///
/// The S3 model (`com.amazonaws.s3#NoSuchKey`) holds the code with the status 404 and the
/// message "The specified key does not exist.". MinIO holds the same code and status
/// (`ErrNoSuchKey` in `cmd/api-errors.go`) and gives it for the source of a `CopyObject`
/// (`CopyObjectHandler` in `cmd/object-handlers.go`).
///
/// `GetObject` has no use for this code: the model names `NoSuchKey` as an error of that
/// operation, so the SDK gives the `GetObjectError::NoSuchKey` variant for it. `CopyObject`
/// names one error only, `ObjectNotInActiveTierError`, so `is_copy_source_missing` reads this
/// code out of the metadata of a `CopyObjectError`.
const NO_SUCH_KEY_CODE: &str = "NoSuchKey";

/// The code that S3 and MinIO give with the status 404 for a bucket that does not exist. A read
/// gives [`BlobRefusal::NoSuchBucket`] for it.
const NO_SUCH_BUCKET_CODE: &str = "NoSuchBucket";

/// Gives the refusal of an answer of the service with `status` and the code `code` of its body,
/// or `None` for an answer that one more attempt can pass.
///
/// A 4xx reports a fault of the request (RFC 9110, section 15.5), so the same request gets the
/// same answer, except for the statuses of [`RETRIABLE_CLIENT_ERROR_STATUSES`] and the codes of
/// [`RETRIABLE_SERVICE_ERROR_CODES`], which ask for one more attempt. A 5xx reports a fault of the
/// server and is not a refusal, and neither is any other status.
fn refusal_of(status: u16, code: Option<&str>) -> Option<BlobRefusal> {
    let refused = (CLIENT_ERROR..SERVER_ERROR).contains(&status)
        && !RETRIABLE_CLIENT_ERROR_STATUSES.contains(&status)
        && !RETRIABLE_SERVICE_ERROR_CODES.contains(&code.unwrap_or_default());
    refused.then_some(match (status, code) {
        (_, Some(NO_SUCH_BUCKET_CODE)) => BlobRefusal::NoSuchBucket,
        (FORBIDDEN, _) => BlobRefusal::AccessDenied,
        (status, _) => BlobRefusal::ClientError { status },
    })
}

/// Gives the refusal of the error of a read, or `None` for an error that is not an answer of the
/// service or that one more attempt can pass ([`refusal_of`]).
///
/// A read sends a key that the backend built, so a 4xx answer to it is not a fault of the caller:
/// the storage refuses the executor. Two 4xx answers are not refusals: a 416 says that the range
/// of the read is not in the object, and each read gives `Ok(None)` for a key that the bucket does
/// not hold before it calls this.
fn read_refusal<E: ProvideErrorMetadata>(error: &SdkError<E, HttpResponse>) -> Option<BlobRefusal> {
    match error {
        SdkError::ServiceError(service_error)
            if service_error.raw().status().as_u16() != RANGE_NOT_SATISFIABLE =>
        {
            refusal_of(
                service_error.raw().status().as_u16(),
                service_error.err().code(),
            )
        }
        _ => None,
    }
}

/// Gives the error of a read that failed with `error`: the error of the service, or the SDK error
/// of a failure without an answer of the service. A refusal ([`read_refusal`]) gets a
/// [`BlobRefusedError`] as its context.
fn read_error<E>(error: SdkError<E, HttpResponse>) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let refusal = read_refusal(&error);
    let error = match error {
        SdkError::ServiceError(service_error) => Error::new(service_error.into_err()),
        error => Error::new(error),
    };
    match refusal {
        Some(refusal) => error.context(BlobRefusedError { refusal }),
        None => error,
    }
}

/// The largest number of bytes of UTF-8 that S3 accepts in an object key.
///
/// [`BlobNameError::TooLong`] in the parent module holds the rule, and this backend gives that
/// error with this limit in it.
const MAX_KEY_BYTES: usize = 1024;

/// The range of the bytes in the body of a response, and the size of the object, that a
/// `Content-Range` gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentRange {
    /// The offset of the first byte of the range.
    first: u64,
    /// The offset of the last byte of the range. The range holds this byte.
    last: u64,
    /// The size of the object, or `None` when the value does not give it as a number. RFC 9110
    /// lets a server give `*` when it does not know the size (section 14.4).
    total: Option<u64>,
}

/// The size of the largest object that S3 holds, 5 TiB. No byte at this offset or after it is in
/// an object.
const MAX_OBJECT_SIZE: u64 = 5 * 1024 * 1024 * 1024 * 1024;

/// Gives the `Range` header of a read of the bytes from `start` to `end`.
///
/// No offset in the header is larger than [`MAX_OBJECT_SIZE`]. A guest gives the offsets as `u64`
/// values, and a negative offset reaches the host as a value at the top of that range. Servers
/// that parse an offset as a signed 64-bit number refuse such a value with an error that is not
/// a range error, or ignore the range: RustFS answers 400, and MinIO sends the whole object. A
/// range that ends at or after [`MAX_OBJECT_SIZE`] is outside every object, and the header with
/// the offsets cut to that size is outside every object too. So S3 answers 416, or a 206 whose
/// range ends before `end`, and the response gives the `BlobRangeError` of the original range.
/// A missing object still gives `NoSuchKey`.
fn range_header(start: u64, end: u64) -> String {
    format!(
        "bytes={}-{}",
        start.min(MAX_OBJECT_SIZE),
        end.min(MAX_OBJECT_SIZE)
    )
}

/// Reads a `Content-Range` of the form `bytes <first>-<last>/<total>` (RFC 9110, section 14.4),
/// or gives `None` for a value of another form.
fn parse_content_range(value: &str) -> Option<ContentRange> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some(ContentRange {
        first: first.parse().ok()?,
        last: last.parse().ok()?,
        total: total.parse().ok(),
    })
}

/// Gives the size of the object from the `Content-Range` of a response to a read of the bytes
/// from `start` to `end`. The range of the response must be that range, and the size must be a
/// number that holds `end`.
fn ranged_object_size(content_range: Option<&str>, start: u64, end: u64) -> Result<u64, Error> {
    let range = content_range
        .and_then(parse_content_range)
        .ok_or_else(|| anyhow!("Missing or invalid S3 Content-Range"))?;
    range
        .total
        .filter(|&total| range.first == start && range.last == end && end < total)
        .ok_or_else(|| anyhow!("Unexpected S3 range"))
}

#[derive(Debug)]
pub struct S3BlobStorage {
    client: aws_sdk_s3::Client,
    config: S3BlobStorageConfig,
}

/// A namespace that storage must reach at startup.
#[derive(Debug, Clone, Copy)]
pub enum S3StartupNamespace {
    Components,
    InitialAgentFiles,
    OplogPayload,
    CompilationCache,
    CustomData,
    CompressedOplog(usize),
    FilesystemSnapshots,
}

type StartupScope<'a> = (&'a str, Box<str>);

pub(crate) fn startup_scopes<'a>(
    config: &'a S3BlobStorageConfig,
    namespaces: &[S3StartupNamespace],
) -> Result<Box<[StartupScope<'a>]>, Error> {
    ensure!(
        !namespaces.is_empty(),
        "S3 startup requires at least one namespace"
    );
    namespaces
        .iter()
        .try_fold(
            Vec::with_capacity(namespaces.len()),
            |mut scopes, namespace| {
                let (bucket, kind): (&str, &str) = match namespace {
                    S3StartupNamespace::Components => {
                        (&config.components_bucket, "component_store")
                    }
                    S3StartupNamespace::InitialAgentFiles => {
                        (&config.initial_agent_files_bucket, "initial_agent_files")
                    }
                    S3StartupNamespace::OplogPayload => {
                        (&config.oplog_payload_bucket, "oplog_payload")
                    }
                    S3StartupNamespace::CompilationCache => {
                        (&config.compilation_cache_bucket, "compilation_cache")
                    }
                    S3StartupNamespace::CustomData => (&config.custom_data_bucket, "custom_data"),
                    S3StartupNamespace::CompressedOplog(level) => (
                        config
                            .compressed_oplog_buckets
                            .get(*level)
                            .with_context(|| {
                                format!(
                                    "No S3 bucket configured for compressed oplog level {level}"
                                )
                            })?,
                        "compressed_oplog",
                    ),
                    S3StartupNamespace::FilesystemSnapshots => {
                        (&config.filesystem_snapshots_bucket, "filesystem_snapshots")
                    }
                };
                if !scopes.iter().any(|(selected, _)| *selected == bucket) {
                    let kind = match namespace {
                        S3StartupNamespace::CompressedOplog(level) if config.namespace_prefixes => {
                            format!("{kind}/{level}")
                        }
                        _ => kind.to_string(),
                    };
                    let prefix = join_blob_key(
                        &config.object_prefix,
                        if config.namespace_prefixes { &kind } else { "" },
                    );
                    let prefix = if prefix.is_empty() {
                        prefix
                    } else {
                        S3BlobStorage::prefix_with_slash(&prefix)
                    };
                    scopes.push((bucket, prefix.into_boxed_str()));
                }
                Ok::<_, Error>(scopes)
            },
        )
        .map(Vec::into_boxed_slice)
}

pub(crate) fn startup_failure(bucket: &str, error: impl Into<Error>) -> Error {
    error
        .into()
        .context(format!("S3 startup check failed for bucket {bucket}"))
}

/// Creates storage after validating its configuration and reaching every required bucket.
/// Any received response establishes reachability, without a permission or existence check.
/// Transport failures retry within one ten-second deadline for all required buckets.
/// A failure returns no storage and retains the concrete cause.
#[async_trait]
pub trait S3BlobStorageFactory: Send {
    async fn create(
        self,
        config: S3BlobStorageConfig,
        startup_namespaces: &[S3StartupNamespace],
    ) -> Result<Arc<dyn BlobStorage>, Error>;
}

pub struct ConfiguredS3BlobStorageFactory {
    loader: aws_config::ConfigLoader,
}

impl Default for ConfiguredS3BlobStorageFactory {
    fn default() -> Self {
        Self {
            loader: aws_config::defaults(BehaviorVersion::latest()),
        }
    }
}

#[async_trait]
impl S3BlobStorageFactory for ConfiguredS3BlobStorageFactory {
    async fn create(
        self,
        config: S3BlobStorageConfig,
        startup_namespaces: &[S3StartupNamespace],
    ) -> Result<Arc<dyn BlobStorage>, Error> {
        let storage =
            S3BlobStorage::with_config_loader(config, startup_namespaces, self.loader).await?;
        // A compressed oplog level publishes its chunks with conditional writes, and has no
        // fallback for a store that ignores them.
        for namespace in startup_namespaces {
            if let S3StartupNamespace::CompressedOplog(level) = namespace {
                storage.check_archive_write_capability(*level).await?;
            }
        }
        Ok(Arc::new(storage))
    }
}

/// Records the HTTP status of the response that the SDK makes the output of a request from.
///
/// The output of a request does not hold the status of its response. The SDK runs
/// `read_before_deserialization` with the response of an attempt, and then makes the output
/// of that attempt from that response (`try_attempt` in
/// `aws_smithy_runtime::client::orchestrator`). The interceptor stores the status of each
/// response that it gets, and `get` gives the status that it stored last. The output comes
/// from the last attempt, so `get` gives the status of the response of that attempt.
#[derive(Debug, Clone, Default)]
struct ResponseStatus {
    status: Arc<Mutex<Option<u16>>>,
    stop_before_body: bool,
}

impl ResponseStatus {
    /// Gives the status that the interceptor stored last, or `None` when it got no response.
    fn get(&self) -> Option<u16> {
        *self.status.lock().unwrap()
    }
}

impl Intercept for ResponseStatus {
    fn name(&self) -> &'static str {
        "ResponseStatus"
    }

    fn read_before_deserialization(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        *self.status.lock().unwrap() = Some(context.response().status().as_u16());
        if self.stop_before_body {
            Err("S3 startup response headers received".into())
        } else {
            Ok(())
        }
    }
}

/// How the backend reads the body of a response to a ranged read. `response_body` selects the
/// variant from the status and the headers of the response, before the body is read.
#[derive(Clone, Copy)]
enum ResponseBody {
    /// The backend uses the body as the bytes of the range. The range has `length` bytes. This
    /// is the variant of a response whose `Content-Range` gives the range.
    Range { length: u64 },
    /// The backend uses the body as the full object, and cuts the range out of it. This is
    /// the variant of a 200 response without a `Content-Range`, unless its `Content-Length`
    /// shows that `end` is not in the object. The backend does not check that the body is the
    /// object, so an error page with the status 200 gets this variant too.
    WholeObject,
}

/// The body of a response does not have the length that the response gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the body of the response is not {expected} bytes long; the backend read {read} bytes of it"
)]
struct BodyLengthError {
    /// The length that the response gave.
    expected: u64,
    /// The number of bytes that the backend read before it stopped.
    read: u64,
}

/// Gives the chunks of the body of a response as a stream.
fn body_chunks(body: ByteStream) -> impl Stream<Item = Result<Bytes, Error>> {
    futures::stream::unfold(body, |mut body| async move {
        body.next()
            .await
            .map(|chunk| (chunk.map_err(Error::from), body))
    })
}

/// Reads the chunks of the body of a response into one buffer.
///
/// With `expected`, the buffer gets that capacity before the first chunk. Thus the read copies
/// each byte one time, and the buffer has no unused capacity. When the process cannot reserve
/// that capacity, the read gives an error and does not stop the process. A body with another
/// length than `expected` gives a [`BodyLengthError`]. The read stops at the first chunk that
/// goes past `expected`, so the buffer does not grow past `expected`. Without `expected`, the
/// buffer grows as the chunks arrive.
async fn read_body(
    chunks: impl Stream<Item = Result<Bytes, Error>>,
    expected: Option<u64>,
) -> Result<Vec<u8>, Error> {
    let mut buffer = Vec::new();
    if let Some(expected) = expected {
        buffer.try_reserve_exact(usize::try_from(expected)?)?;
    }
    let (buffer, read) = chunks
        .try_fold((buffer, 0_u64), |(mut buffer, read), chunk| async move {
            let read = read.saturating_add(chunk.len() as u64);
            match expected {
                Some(expected) if read > expected => {
                    Err(Error::from(BodyLengthError { expected, read }))
                }
                _ => {
                    buffer.extend_from_slice(&chunk);
                    Ok((buffer, read))
                }
            }
        })
        .await?;
    match expected {
        Some(expected) if read != expected => Err(BodyLengthError { expected, read }.into()),
        _ => Ok(buffer),
    }
}

/// Cuts the bytes from `start` to `end` out of `blob`, which holds the full blob. The result uses
/// the buffer of `blob`, so the cut makes no copy of the blob. Both offsets are inclusive, and the
/// rules of [`blob_positions`] apply.
fn cut_range(mut blob: Vec<u8>, start: u64, end: u64) -> Result<Vec<u8>, BlobRangeError> {
    let positions = blob_positions(blob.len(), start, end)?;
    blob.truncate(positions.end() + 1);
    blob.drain(..*positions.start());
    Ok(blob)
}

async fn check_startup_access(
    client: &Client,
    config: &S3BlobStorageConfig,
    bucket: &str,
    prefix: &str,
) -> Result<(), SdkError<ListObjectsV2Error>> {
    with_retries_customized(
        "s3",
        "startup",
        None,
        &config.retries,
        &(client, bucket, prefix),
        |(client, bucket, prefix)| {
            Box::pin(async move {
                let status = ResponseStatus {
                    stop_before_body: true,
                    ..Default::default()
                };
                let result = client
                    .list_objects_v2()
                    .bucket(*bucket)
                    .prefix(*prefix)
                    .max_keys(1)
                    .customize()
                    .config_override(
                        aws_sdk_s3::config::Builder::new()
                            .auth_scheme_preference([AuthSchemeId::new("noAuth")]),
                    )
                    .interceptor(status.clone())
                    .send()
                    .await;
                if status.get().is_some() {
                    Ok(())
                } else {
                    result.map(|_| ())
                }
            })
        },
        |error| match error {
            SdkError::TimeoutError(_) => true,
            SdkError::DispatchFailure(error) => {
                error.is_io()
                    || error.is_timeout()
                    || error.as_other() == Some(ErrorKind::TransientError)
            }
            _ => false,
        },
        |_| None,
        true,
    )
    .await
}

impl S3BlobStorage {
    /// Connects to S3 and checks reachability of the required namespace buckets.
    pub async fn new(
        config: S3BlobStorageConfig,
        startup_namespaces: &[S3StartupNamespace],
    ) -> Result<Self, Error> {
        Self::with_config_loader(
            config,
            startup_namespaces,
            aws_config::defaults(BehaviorVersion::latest()),
        )
        .await
    }

    async fn with_config_loader(
        config: S3BlobStorageConfig,
        startup_namespaces: &[S3StartupNamespace],
        config_builder: aws_config::ConfigLoader,
    ) -> Result<Self, Error> {
        config.validate()?;
        startup_scopes(&config, startup_namespaces)?;
        let mut config_builder = config_builder.region(Region::new(config.region.clone()));

        if let Some(endpoint_url) = &config.aws_endpoint_url {
            info!("The AWS endpoint url for blob storage is {}", &endpoint_url);
            config_builder = config_builder.endpoint_url(endpoint_url);
        }

        if let Some(credentials) = config.aws_credentials.clone() {
            let creds = Credentials::new(
                credentials.access_key_id,
                credentials.secret_access_key,
                None,
                None,
                credentials.provider_name.leak(),
            );
            config_builder = config_builder.credentials_provider(creds);
        }

        let sdk_config = config_builder.load().await;

        let s3_config: aws_sdk_s3::config::Config = (&sdk_config).into();

        let mut s3_config_builder = s3_config
            .to_builder()
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled())
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired);

        if let Some(path_style) = &config.aws_path_style {
            s3_config_builder = s3_config_builder.force_path_style(*path_style);
        }

        let storage = Self::with_sdk_config(config, s3_config_builder.build());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let scopes = startup_scopes(&storage.config, startup_namespaces)?;
        let storage_ref = &storage;
        futures::stream::iter(scopes.iter().map(Ok::<_, Error>))
            .try_for_each(|(bucket, prefix)| async move {
                tokio::time::timeout_at(
                    deadline,
                    check_startup_access(&storage_ref.client, &storage_ref.config, bucket, prefix),
                )
                .await
                .map_err(|error| startup_failure(bucket, error))?
                .map_err(|error| startup_failure(bucket, error))
            })
            .await?;
        Ok(storage)
    }

    /// Checks the conditional writes needed by the compressed oplog at `level`, in a synthetic
    /// durable archive namespace: the nil environment and the type tag 0. This is an explicit
    /// check, separate from startup reachability. It needs permission to put, read and delete the
    /// probe object below that prefix with the archive client credentials (the replacement reads
    /// the ETag with `HeadObject`), so a policy that only allows the prefixes of real environments
    /// fails it.
    /// It does not check permissions on worker keys or prove atomicity against concurrent writes.
    ///
    /// Wait for the check to finish so it can delete its exact, never-reused key on failure.
    /// A failed cleanup or a late write can leave a probe object. In a versioned bucket, deletion
    /// hides the object but does not remove its version history.
    pub async fn check_archive_write_capability(&self, level: usize) -> Result<(), Error> {
        const TIMEOUT: Duration = Duration::from_secs(10);
        let bucket = self
            .config
            .compressed_oplog_buckets
            .get(level)
            .with_context(|| {
                format!("No S3 bucket configured for compressed oplog level {level}")
            })?;
        let namespace = BlobStorageNamespace::CompressedOplog {
            environment_id: EnvironmentId(Uuid::nil()),
            agent_mode: AgentMode::Durable,
            type_tag: 0,
            level,
        };
        // Real archive objects are below an agent directory, not at the namespace root.
        let name = format!("golem-archive-write-probe-{}", Uuid::new_v4());
        let path = normalized_blob_path(Path::new(&name))?;
        let key = self.key_of(&namespace, &path)?;
        let delete = || self.client.delete_object().bucket(bucket).key(&key).send();

        let check = async {
            let etag = self
                .reserve_archive_chunk_once(&namespace, &path, name.as_bytes())
                .await
                .context("Failed to create the probe reservation")?;
            ensure!(
                self.replace_archive_chunk_reservation(&namespace, &path, &etag, b"current")
                    .await
                    .context("Failed to test replacement with the current ETag")?,
                "S3 refused If-Match with the current ETag"
            );
            // The replacement changed the body, so the reservation ETag is stale.
            ensure!(
                !self
                    .replace_archive_chunk_reservation(&namespace, &path, &etag, b"stale")
                    .await
                    .context("Failed to test replacement with a stale ETag")?,
                "S3 accepted If-Match with a stale ETag"
            );
            delete()
                .await
                .context("Failed to delete the probe object")?;
            ensure!(
                !self
                    .replace_archive_chunk_reservation(&namespace, &path, &etag, b"deleted")
                    .await
                    .context("Failed to test replacement of a deleted object")?,
                "S3 accepted If-Match on a deleted object"
            );
            Ok(())
        };
        let result = tokio::time::timeout(TIMEOUT, check)
            .await
            .context("Timed out checking S3 archive writes")
            .flatten();
        if let Err(mut error) = result {
            let cleanup = tokio::time::timeout(TIMEOUT, delete())
                .await
                .context("Timed out deleting the probe key")
                .and_then(|result| result.map_err(Error::from));
            if let Err(cleanup) = cleanup {
                error = error.context(format!("Probe cleanup also failed: {cleanup:#}"));
            }
            return Err(error.context(format!(
                "S3 archive write capability check failed for level {level}, bucket {bucket}, key {key}"
            )));
        }
        Ok(())
    }

    /// Creates a reservation at a fresh key and returns its ETag. This sends one request:
    /// retrying creation at the same key could restore the ETag after a delete. An error can
    /// leave a reservation behind; abandon the key rather than sending another create.
    async fn reserve_archive_chunk_once(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        reservation: &[u8],
    ) -> Result<String, Error> {
        let key = self.key_of(namespace, path)?;
        let result = self
            .client
            .put_object()
            .bucket(self.bucket_of(namespace))
            .key(key)
            .if_none_match("*")
            .body(ByteStream::from(Bytes::copy_from_slice(reservation)))
            .customize()
            .config_override(
                aws_sdk_s3::config::Builder::new()
                    .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled()),
            )
            .send()
            .await?;
        let etag = result
            .e_tag()
            .context("S3 did not return a reservation ETag")?;
        Self::validate_archive_reservation_etag(etag)?;
        Ok(etag.to_owned())
    }

    /// Replaces the exact reservation. A missing or superseded reservation refuses the write.
    /// An uncertain result must be reconciled by reading the key, not by refreshing the ETag.
    /// An empty `etag` names the zero-byte reservation: the key is read for its current ETag,
    /// and is replaced only while it still holds no bytes.
    async fn replace_archive_chunk_reservation(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        etag: &str,
        chunk: &[u8],
    ) -> Result<bool, Error> {
        let key = self.key_of(namespace, path)?;
        let current;
        let etag = if etag.is_empty() {
            let bucket = self.bucket_of(namespace);
            let op_id = format!("{bucket} - {key:?}");
            let Some(head) = self
                .head_object("oplog_archive", "reservation", bucket, key.clone(), op_id)
                .await?
            else {
                return Ok(false);
            };
            if head.content_length() != Some(0) {
                return Ok(false);
            }
            current = head
                .e_tag()
                .context("S3 did not return a reservation ETag")?
                .to_owned();
            &current
        } else {
            etag
        };
        Self::validate_archive_reservation_etag(etag)?;
        let result = self
            .client
            .put_object()
            .bucket(self.bucket_of(namespace))
            .key(key)
            .if_match(etag)
            .body(ByteStream::from(Bytes::copy_from_slice(chunk)))
            .customize()
            .config_override(
                aws_sdk_s3::config::Builder::new()
                    .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled()),
            )
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(error))
                if Self::is_precondition_failed(error.raw())
                    || error.err().code() == Some(NO_SUCH_KEY_CODE) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn validate_archive_reservation_etag(etag: &str) -> Result<(), Error> {
        // Do not allow a wildcard, weak validator, or list in an exact replacement.
        ensure!(
            etag.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .is_some_and(|tag| {
                    !tag.is_empty() && tag.bytes().all(|b| b == b'!' || (b'#'..=b'~').contains(&b))
                }),
            "S3 archive reservation requires a single strong ETag"
        );
        Ok(())
    }

    /// Makes a blob storage that sends its requests through a client with the given S3 settings.
    fn with_sdk_config(config: S3BlobStorageConfig, sdk_config: aws_sdk_s3::Config) -> Self {
        Self {
            client: aws_sdk_s3::Client::from_conf(sdk_config),
            config,
        }
    }

    fn bucket_of(&self, namespace: &BlobStorageNamespace) -> &String {
        match namespace {
            BlobStorageNamespace::CompilationCache => &self.config.compilation_cache_bucket,
            BlobStorageNamespace::CustomStorage { .. } => &self.config.custom_data_bucket,
            BlobStorageNamespace::OplogPayload { .. } => &self.config.oplog_payload_bucket,
            BlobStorageNamespace::CompressedOplog { level, .. } => {
                &self.config.compressed_oplog_buckets[*level]
            }
            BlobStorageNamespace::InitialAgentFiles { .. } => {
                &self.config.initial_agent_files_bucket
            }
            BlobStorageNamespace::ComponentUploads { .. } => &self.config.components_bucket,
            BlobStorageNamespace::PublishedBlobs => &self.config.components_bucket,
            BlobStorageNamespace::FilesystemSnapshots { .. } => {
                &self.config.filesystem_snapshots_bucket
            }
        }
    }

    /// Gives the key prefix of the namespace: the object prefix of the configuration, then the
    /// segments of the namespace, with `/` between two of them on every host.
    ///
    /// With `namespace_prefixes`, the segments are the [`namespace_segments`] of the namespace,
    /// which keep each namespace apart from the others in one bucket. Without it, the segments
    /// come from [`Self::bucket_prefix_of`], and only the bucket of the namespace keeps it apart.
    fn prefix_of(&self, namespace: &BlobStorageNamespace) -> String {
        let namespace_prefix = if self.config.namespace_prefixes {
            namespace_segments(namespace).join("/")
        } else {
            Self::bucket_prefix_of(namespace)
        };

        join_blob_key(&self.config.object_prefix, &namespace_prefix)
    }

    /// Gives the key prefix of the namespace in its own bucket, without the object prefix. It does
    /// not name the kind of the namespace, and the prefix of a compressed oplog does not hold its
    /// level, so two namespaces can share a prefix when they share a bucket.
    fn bucket_prefix_of(namespace: &BlobStorageNamespace) -> String {
        match namespace {
            BlobStorageNamespace::CompilationCache => "compilation_cache".to_string(),
            BlobStorageNamespace::PublishedBlobs => "published_blobs".to_string(),
            BlobStorageNamespace::ComponentUploads { account_id } => {
                format!("component_uploads/{account_id}")
            }
            BlobStorageNamespace::CustomStorage { environment_id }
            | BlobStorageNamespace::InitialAgentFiles { environment_id } => {
                environment_id.to_string()
            }
            BlobStorageNamespace::OplogPayload {
                environment_id,
                agent_id,
                agent_mode,
            } => {
                let mode = super::agent_mode_prefix(*agent_mode);
                let agent = agent_path_segment(agent_id);
                format!("{mode}/{environment_id}/{agent}")
            }
            BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag,
                agent_mode,
                ..
            } => {
                let mode = super::agent_mode_prefix(*agent_mode);
                format!("{mode}/{environment_id}/{type_tag:08x}")
            }
            BlobStorageNamespace::FilesystemSnapshots {
                environment_id,
                agent_id,
                fingerprint,
            } => {
                // The fingerprint of the incarnation is the segment below the agent.
                let agent = agent_path_segment(agent_id);
                format!("{environment_id}/{agent}/{}", fingerprint.0)
            }
        }
    }

    /// Gives the object key of the blob at `path` in `namespace`, or a [`BlobNameError`].
    ///
    /// The key is the prefix of the namespace, then `/`, then the text of `path`, on every host.
    /// The key of the root of a namespace is the prefix and a `/` after it. The prefix holds the
    /// environment id, so the key is never empty.
    ///
    /// Each key that the backend makes of a blob path comes from this function or from
    /// `dir_marker_key_of`, so each such key satisfies the rules of [`BlobNameError`]. Two
    /// things that the backend sends are not keys of a blob path: `list_objects` and
    /// `prefix_has_objects` send a key of this function with a `/` at its end as a prefix,
    /// and `delete_dir` sends the keys of the response of a listing, which are the keys of
    /// objects that the bucket holds.
    fn key_of(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath,
    ) -> Result<String, BlobNameError> {
        Self::checked_key(format!("{}/{}", self.prefix_of(namespace), path.text()?))
    }

    /// Gives the key of the object that records the directory at `key`, or a
    /// [`BlobNameError`]. `key` comes from `key_of`, of a path that is not at the root of its
    /// namespace, so `key` does not end with `/` and the marker key has one separator before
    /// [`DIR_MARKER`]. A key with two separators in a row is a key that MinIO rejects.
    ///
    /// The object has the name [`DIR_MARKER`] in the directory, so its key is longer than
    /// `key`. S3 measures the key of the object, so it is that key which has to fit
    /// [`MAX_KEY_BYTES`], and the length is the one rule that this function applies. The NUL
    /// rule and the dot-segment rule hold for the marker key when they hold for `key`, which
    /// `checked_key` has already applied to `key`, because [`DIR_MARKER`] has no NUL byte and
    /// is neither `.` nor `..`. The reserved rule cannot hold for the marker key: its last
    /// segment is [`DIR_MARKER`] by construction, because this is the object that the backend
    /// keeps that name for.
    ///
    /// A key that fits [`MAX_KEY_BYTES`] can have a marker key that does not, so a caller
    /// that looks for a directory reads the error as "this directory has no marker object"
    /// (`exists`, `get_metadata`), and only the caller that writes the marker gives the error
    /// to the guest (`create_dir`).
    fn dir_marker_key_of(key: &str) -> Result<String, BlobNameError> {
        Self::checked_length(format!("{key}/{DIR_MARKER}"))
    }

    /// Tells if the object key is the key of the marker object that `create_dir` writes for a
    /// directory (`dir_marker_key_of`).
    fn is_dir_marker(key: &str) -> bool {
        key.rsplit('/').next() == Some(DIR_MARKER)
    }

    /// Gives the path that `list_dir` lists for the object key of a listing of the directory at
    /// `directory_key`, or `None` when the key lists nothing.
    ///
    /// A blob directly in the directory lists its own path. The marker of a directory below the
    /// directory lists the path of that directory, and every other key below lists nothing. The
    /// keys are read at `/` only, on every host, so a `\` is a character of a name. A key that
    /// ends with `/`, which other S3 tools write for a directory, lists the path without the `/`.
    fn listed_path(namespace_root: &str, directory_key: &str, object_key: &str) -> Option<PathBuf> {
        let directory_key = directory_key.trim_end_matches('/');
        let object_key = object_key.trim_end_matches('/');
        let is_dir_marker = Self::is_dir_marker(object_key);
        let parent = object_key.rsplit_once('/').map(|(parent, _)| parent);
        let is_nested = parent != Some(directory_key);

        let listed_key = if is_nested {
            is_dir_marker.then_some(parent?)
        } else if is_dir_marker {
            None
        } else {
            Some(object_key)
        }?;

        listed_key
            .strip_prefix(namespace_root)
            .and_then(|path| path.strip_prefix('/'))
            .map(PathBuf::from)
    }

    /// Applies the rules of [`BlobNameError`] to an object key. Gives the key when it
    /// satisfies each rule.
    ///
    /// `check_blob_name` holds the three rules that read the text of a name, and
    /// `normalized_blob_path` has already applied them to the blob path. This call applies them
    /// to the full key, so an `object_prefix` of the configuration gets them too. The length is
    /// the rule of this backend alone: S3 measures the full key, and only this backend builds
    /// it.
    fn checked_key(key: String) -> Result<String, BlobNameError> {
        check_blob_name(&key)?;
        Self::checked_length(key)
    }

    /// Gives the key when it has at most [`MAX_KEY_BYTES`] bytes of UTF-8.
    fn checked_length(key: String) -> Result<String, BlobNameError> {
        if key.len() > MAX_KEY_BYTES {
            return Err(BlobNameError::TooLong {
                length: key.len(),
                max: MAX_KEY_BYTES,
            });
        }
        Ok(key)
    }

    /// Tells what the bucket holds at one object key: the head of the object, or `None` when
    /// the bucket holds no object there.
    ///
    /// The key is a key of this backend (`key_of` or `dir_marker_key_of`), so S3 accepts it.
    /// The request goes again while the error of an attempt is one that one more attempt can
    /// pass (`is_head_object_error_retriable`), and every other error of the service comes to
    /// the caller. A key that the bucket does not hold is not such an error: it is the answer.
    async fn head_object(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        bucket: &str,
        key: String,
        op_id: String,
    ) -> Result<Option<HeadObjectOutput>, Error> {
        let result = with_retries_customized(
            target_label,
            op_label,
            Some(op_id),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .head_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .send()
                        .await
                })
            },
            Self::is_head_object_error_retriable,
            Self::head_object_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok(head) => Ok(Some(head)),
            Err(SdkError::ServiceError(service_error))
                if matches!(service_error.err(), HeadObjectError::NotFound(_)) =>
            {
                Ok(None)
            }
            Err(err) => Err(read_error(err)),
        }
    }

    /// Gives the time of the last change of the object.
    ///
    /// S3 sends that time in each response to a `HeadObject`, so a response without it is not
    /// one that S3 sends.
    fn last_modified_of(head: &HeadObjectOutput) -> Timestamp {
        Timestamp::from(
            head.last_modified()
                .expect("S3 gave no time of the last change of the object")
                .to_millis()
                .expect("failed to convert date-time value to millis") as u64,
        )
    }

    fn encode_copy_source_key(key: &str) -> String {
        let mut encoded = String::with_capacity(key.len());
        for b in key.bytes() {
            let ch = b as char;
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '/') {
                encoded.push(ch);
            } else {
                encoded.push_str(&format!("%{:02X}", b));
            }
        }
        encoded
    }

    /// Gives the prefix that lists what is below a key: the key and one `/` after it.
    ///
    /// A key that already ends with a `/` is its own prefix. `list_objects` and
    /// `prefix_has_objects` both list what is below a key, so they make the prefix here and
    /// cannot read the same key in two ways.
    fn prefix_with_slash(prefix: &str) -> String {
        if prefix.ends_with('/') {
            prefix.to_string()
        } else {
            format!("{prefix}/")
        }
    }

    async fn list_objects(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<Object>, Error> {
        let mut result = Vec::new();
        let mut cont: Option<String> = None;
        let prefix_with_slash = Self::prefix_with_slash(prefix);

        loop {
            let response = with_retries_customized(
                target_label,
                op_label,
                Some(format!("{bucket} - {prefix}")),
                &self.config.retries,
                &(self.client.clone(), bucket, prefix_with_slash.clone(), cont),
                |(client, bucket, prefix, cont)| {
                    Box::pin(async move {
                        client
                            .list_objects_v2()
                            .bucket(*bucket)
                            .prefix(prefix.clone())
                            .set_continuation_token(cont.clone())
                            .send()
                            .await
                    })
                },
                Self::is_list_objects_v2_error_retriable,
                Self::sdk_error_as_loggable_string,
                false,
            )
            .await
            .map_err(read_error)?;

            result.extend(response.contents().iter().cloned());
            if let Some(cont_token) = response.next_continuation_token() {
                cont = Some(cont_token.to_string());
            } else {
                break;
            }
        }

        Ok(result)
    }

    /// Returns whether any object exists under the given prefix (treated as a
    /// directory, i.e. with a trailing `/`). Used to detect implicit directories
    /// that have children but no explicit `__dir_marker`.
    ///
    /// The prefix is a key with a `/` after it, so it has one byte more than the key and can
    /// have more bytes than [`MAX_KEY_BYTES`]. MinIO accepts such a prefix: it reads the
    /// prefix of a listing with `IsValidObjectPrefix`, which counts no bytes
    /// (`validateListObjectsArgs` in `cmd/bucket-listobjects-handlers.go` and
    /// `checkListObjsArgs` in `cmd/object-api-input-checks.go`), and it counts the 1024 bytes
    /// of a name only for an object (`checkObjectNameForLengthAndSlash`). The API reference of
    /// S3 gives no limit for the `prefix` parameter of ListObjectsV2 and does not say what S3
    /// does with a prefix that has more bytes than a key, so this doc does not say it
    /// either.
    async fn prefix_has_objects(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        bucket: &str,
        prefix: &str,
    ) -> Result<bool, Error> {
        let prefix_with_slash = Self::prefix_with_slash(prefix);

        let response = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {prefix}")),
            &self.config.retries,
            &(self.client.clone(), bucket, prefix_with_slash),
            |(client, bucket, prefix)| {
                Box::pin(async move {
                    client
                        .list_objects_v2()
                        .bucket(*bucket)
                        .prefix(prefix.clone())
                        // Only count objects strictly under the prefix, never an
                        // object whose key is exactly `<prefix>/` (a degenerate
                        // self-placeholder), so it is not mistaken for a child.
                        .start_after(prefix.clone())
                        .max_keys(1)
                        .send()
                        .await
                })
            },
            Self::is_list_objects_v2_error_retriable,
            Self::sdk_error_as_loggable_string,
            false,
        )
        .await
        .map_err(read_error)?;

        Ok(!response.contents().is_empty())
    }

    /// Tells how the backend reads the body of a response to a ranged read, before the body is
    /// read.
    ///
    /// `status`, `content_range` and `content_length` are the status, the `Content-Range` and
    /// the `Content-Length` of the response.
    ///
    /// A `Content-Range` that gives the range `start` to `end` selects `Range`. A
    /// `Content-Range` that starts at `start` and ends before `end` gives a `BlobRangeError`.
    /// Any other `Content-Range` gives a different error. So does a range with more bytes than
    /// a `u64` counts, which is only the range 0 to `u64::MAX`.
    ///
    /// The backend uses the body of a 200 response without a `Content-Range` as the full object
    /// (RFC 9110, section 15.3.1). RFC 9110 lets a server ignore the range and give this
    /// response (sections 14.2 and 15.5.17). The backend uses the `Content-Length` of this
    /// response as the size of the object. A `Content-Length` that shows that `end` is not in
    /// the object gives a `BlobRangeError` before the body is read. Without a `Content-Length`,
    /// the backend uses the length of the body as the size. The backend does not check that the
    /// body is the object. A 200 response with a different body, for example an error page,
    /// gives the range of that body.
    ///
    /// The check of the `Content-Length` trusts the server. A server can send a
    /// `Content-Length` that is shorter than its body. Then a range with `end` at or after that
    /// `Content-Length` gets a `BlobRangeError`, even if the range is in the object. The guest
    /// gets that as invalid input. `DefaultBlobStoreService::get_data` in
    /// `golem_worker_executor::services::blob_store` maps a `BlobRangeError` to
    /// `BlobStoreError::InvalidInput`. `classify_blob_store_error` in
    /// `golem_worker_executor::durable_host::blobstore` makes that permanent. Without the
    /// check, the SDK rejects such a body (`ContentLengthEnforcingBody` in
    /// `aws_smithy_runtime`). `get_data` maps that error to `BlobStoreError::TransientBackend`,
    /// which `classify_blob_store_error` makes transient. The executor retries a transient
    /// error (`try_trigger_retry` in `golem_worker_executor::durable_host::durability`).
    ///
    /// Any other response without a `Content-Range` gives a different error. A 206 response
    /// holds a part of the object (section 15.3.7). Without a `Content-Range`, the backend does
    /// not know which part. Its `Content-Length` does not give the size of the object, and its
    /// body does not give the range.
    fn response_body(
        status: u16,
        content_range: Option<&str>,
        content_length: Option<i64>,
        start: u64,
        end: u64,
    ) -> Result<ResponseBody, Error> {
        let Some(content_range) = content_range else {
            let size = content_length.and_then(|length| u64::try_from(length).ok());
            return match (status, size) {
                (HTTP_OK, Some(size)) if end >= size => Err(BlobRangeError { start, end }.into()),
                (HTTP_OK, _) => Ok(ResponseBody::WholeObject),
                _ => Err(anyhow!(
                    "S3 returned the status {status} with no content range for the byte range {start}-{end}"
                )),
            };
        };
        let returned = parse_content_range(content_range);
        let length = end.checked_sub(start).and_then(|last| last.checked_add(1));
        match (returned, length) {
            (Some(ContentRange { first, last, .. }), Some(length))
                if first == start && last == end =>
            {
                Ok(ResponseBody::Range { length })
            }
            (Some(ContentRange { first, last, .. }), _) if first == start && last < end => {
                Err(BlobRangeError { start, end }.into())
            }
            _ => Err(anyhow!(
                "S3 returned the content range {content_range:?} for the byte range {start}-{end}"
            )),
        }
    }

    /// Deletes objects in requests of at most [`MAX_KEYS_PER_DELETE_OBJECTS`] keys, one request
    /// at a time.
    ///
    /// An empty list sends no request. When the last attempt of a request has an error, the
    /// deletion stops and gives that error.
    async fn delete_keys(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        bucket: &str,
        keys: &[ObjectIdentifier],
    ) -> Result<(), Error> {
        futures::stream::iter(keys.chunks(MAX_KEYS_PER_DELETE_OBJECTS).map(Ok))
            .try_for_each(|chunk| {
                self.delete_objects_request(target_label, op_label, bucket, chunk)
            })
            .await
    }

    /// Sends one `DeleteObjects` request in quiet mode, with retries.
    ///
    /// In quiet mode S3 reports only failed keys. Retry only those keys, and only if all their
    /// errors are transient. If the SDK gives no usable result, keep the current set of keys.
    async fn delete_objects_request(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        bucket: &str,
        keys: &[ObjectIdentifier],
    ) -> Result<(), Error> {
        let delete = Delete::builder()
            .set_objects(Some(keys.to_vec()))
            .quiet(true)
            .build()?;
        with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {} keys", keys.len())),
            &self.config.retries,
            &(&self.client, bucket, Mutex::new(delete)),
            |(client, bucket, pending)| {
                Box::pin(async move {
                    let delete = pending.lock().unwrap().clone();
                    let requested = delete.objects().len();
                    let output = client
                        .delete_objects()
                        .bucket(*bucket)
                        .delete(delete)
                        .send()
                        .await
                        .map_err(SdkErrorOrCustomError::sdk_error)?;

                    let errors = output.errors();
                    let Some(first) = errors.first() else {
                        return Ok(());
                    };
                    let mut pending = pending.lock().unwrap();
                    let requested_keys: HashSet<_> =
                        pending.objects().iter().map(ObjectIdentifier::key).collect();
                    let permanent = errors.iter().find(|error| {
                        !RETRIABLE_SERVICE_ERROR_CODES.contains(&error.code().unwrap_or_default())
                            || !error.key().is_some_and(|key| requested_keys.contains(key))
                    });
                    let retriable = permanent.is_none();
                    if retriable {
                        let failed_keys: HashSet<_> = errors.iter().filter_map(|error| error.key()).collect();
                        pending.objects.retain(|object| failed_keys.contains(object.key()));
                    }
                    let error = permanent.unwrap_or(first);
                    Err(SdkErrorOrCustomError::CustomError {
                        error: anyhow!(
                            "S3 did not delete {} of {requested} keys in bucket {bucket}; key error: {}: {}: {}",
                            errors.len(),
                            error.key().unwrap_or_default(),
                            error.code().unwrap_or_default(),
                            error.message().unwrap_or_default(),
                        ),
                        retriable,
                    })
                })
            },
            |err| err.is_retriable(Self::is_delete_objects_error_retriable),
            SdkErrorOrCustomError::as_loggable,
            false,
        )
        .await
        .map_err(|err| match err {
            SdkErrorOrCustomError::SdkError(err) => Error::new(err),
            SdkErrorOrCustomError::CustomError { error, .. } => error,
        })
    }

    /// Tells whether a `GetObject` error is a missing key or a 416. The retry loop stops at
    /// such an error: the backend does not send the request again, does not write the error to
    /// the error log, and does not count it as a failure.
    ///
    /// What the backend then gives is set at each `get_object` call. `get_raw`, `get_stream`
    /// and `get_raw_slice` give `Ok(None)` for a missing key. `get_raw_slice` gives an
    /// `Err` that holds a `BlobRangeError` for a 416. `get_raw` and `get_stream` send no
    /// range, and give a 416 as an `Err` that holds the SDK error.
    fn is_final_get_object_error(error: &GetObjectError, response: &HttpResponse) -> bool {
        matches!(error, NoSuchKey(_)) || Self::is_range_not_satisfiable(response)
    }

    fn is_get_object_error_retriable(error: &SdkError<GetObjectError>) -> bool {
        match error {
            SdkError::ServiceError(service_error) => {
                !Self::is_final_get_object_error(service_error.err(), service_error.raw())
                    && read_refusal(error).is_none()
            }
            _ => true,
        }
    }

    /// Tells whether the status of a response is 416 (`RANGE_NOT_SATISFIABLE`).
    fn is_range_not_satisfiable(response: &HttpResponse) -> bool {
        response.status().as_u16() == RANGE_NOT_SATISFIABLE
    }

    fn is_head_object_error_retriable(error: &SdkError<HeadObjectError>) -> bool {
        match error {
            SdkError::ServiceError(service_error) => {
                !matches!(service_error.err(), HeadObjectError::NotFound(_))
                    && read_refusal(error).is_none()
            }
            _ => true,
        }
    }

    /// Tells whether the retry loop sends a `PutObject` request again after an error.
    ///
    /// An error that stays for every attempt of the same request stops the loop
    /// (`is_permanent_put_object_error`): each attempt of it writes no object, and one
    /// `PutObject` can carry 5 GiB, so the attempts that follow cost the time of that body
    /// again and give the same answer. The error then reaches the caller as it is. Every other
    /// error keeps the loop, as it does for the shape of an error that carries no response:
    /// the transport, the timeout and the construction of the request.
    fn is_put_object_error_retriable(error: &SdkError<PutObjectError>) -> bool {
        match error {
            SdkError::ServiceError(service_error) => !Self::is_permanent_put_object_error(
                service_error.err(),
                service_error.raw().status().as_u16(),
            ),
            _ => true,
        }
    }

    /// Tells whether a `PutObject` error of the service stays for every attempt of the same
    /// request.
    ///
    /// The S3 model names four errors of `PutObject`, and it marks each of them as an error of
    /// the client with the status 400: the request carries the wrong encryption parameters for
    /// the session (`EncryptionTypeMismatch`), a parameter or a header of it is not valid
    /// (`InvalidRequest`), its write offset does not match the size of the object
    /// (`InvalidWriteOffset`), or the object already has the 10,000 parts that S3 accepts
    /// (`TooManyParts`). Each of them is a fault of the request that the caller sent, and the
    /// backend sends the same request again, so it would get the same answer. The SDK reads the
    /// code of the body and not the status, so the variant holds whatever status carries the
    /// code.
    ///
    /// The model names no other error, so the SDK gives every other code as
    /// `PutObjectError::Unhandled` and keeps the code of the body in the metadata of the
    /// error. The status of the response is what tells those apart: a 4xx reports a fault of
    /// the request (RFC 9110, section 15.5), for example `EntityTooLarge` for a body over 5
    /// GiB, `AccessDenied` for a key that the credentials cannot write, or
    /// `XMinioInvalidObjectName` for a name that MinIO does not accept. A 5xx reports a fault
    /// of the server (section 15.6) and keeps the loop, and so does every other status.
    ///
    /// The cost of the status rule is the 4xx answer that one more attempt could pass:
    /// credentials that a provider refreshes between two attempts (`ExpiredToken`), a clock
    /// that a host corrects (`RequestTimeTooSkewed`), or a conflicting operation on the same
    /// key (`OperationAborted`, status 409). The SDK does not send those again either, and the
    /// caller of a guest operation still gets its own retry:
    /// `golem_worker_executor::services::blob_store` makes a `BlobStoreError::TransientBackend`
    /// of an error that is not a [`BlobNameError`], which the executor retries.
    /// [`RETRIABLE_CLIENT_ERROR_STATUSES`] and [`RETRIABLE_SERVICE_ERROR_CODES`] keep the 4xx
    /// answers that ask for one more attempt.
    fn is_permanent_put_object_error(error: &PutObjectError, status: u16) -> bool {
        if matches!(
            error,
            PutObjectError::EncryptionTypeMismatch(_)
                | PutObjectError::InvalidRequest(_)
                | PutObjectError::InvalidWriteOffset(_)
                | PutObjectError::TooManyParts(_)
        ) {
            return true;
        }

        refusal_of(status, error.meta().code()).is_some()
    }

    /// Tells whether a response says that the key already has an object
    /// ([`PRECONDITION_FAILED`]).
    fn is_precondition_failed(response: &HttpResponse) -> bool {
        response.status().as_u16() == PRECONDITION_FAILED
    }

    /// Tells whether the retry loop sends a `PutObject` with `If-None-Match: *` again after an
    /// error.
    ///
    /// A [`CONFLICT`] keeps the loop. A request on the same key ran at the same time, and the next
    /// attempt gets the answer for the key as it is then. Every other error follows
    /// `is_put_object_error_retriable`, so a [`PRECONDITION_FAILED`], which is an error of the
    /// client, stops the loop.
    fn is_put_if_absent_error_retriable(error: &SdkError<PutObjectError>) -> bool {
        match error {
            SdkError::ServiceError(service_error)
                if service_error.raw().status().as_u16() == CONFLICT =>
            {
                true
            }
            _ => Self::is_put_object_error_retriable(error),
        }
    }

    /// Gives the text that the retry loop records for an error of a `PutObject` with
    /// `If-None-Match: *`. Gives `None` for an error that the loop does not record and does not
    /// count as a failure.
    ///
    /// A key that already has an object ([`PRECONDITION_FAILED`]) is an answer and not a failure.
    /// So it stays out of the error log and out of the failure counter. Every other error gets its
    /// text.
    fn put_if_absent_error_as_loggable(error: &SdkError<PutObjectError>) -> Option<String> {
        match error {
            SdkError::ServiceError(service_error)
                if Self::is_precondition_failed(service_error.raw()) =>
            {
                None
            }
            _ => Some(Self::error_string(error)),
        }
    }

    /// A listing sends a prefix that the backend built, so a refusal of it ([`read_refusal`]) is
    /// final, as for a read.
    fn is_list_objects_v2_error_retriable(
        error: &SdkError<aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error>,
    ) -> bool {
        read_refusal(error).is_none()
    }

    fn is_delete_object_error_retriable(
        _error: &SdkError<aws_sdk_s3::operation::delete_object::DeleteObjectError>,
    ) -> bool {
        true
    }

    fn is_delete_objects_error_retriable(
        _error: &SdkError<aws_sdk_s3::operation::delete_objects::DeleteObjectsError>,
    ) -> bool {
        true
    }

    /// Tells whether a `CopyObject` error says that the source key is not there.
    ///
    /// The SDK gives the error as `CopyObjectError::Unhandled` and keeps the code of the body
    /// in the metadata of the error: `CopyObject` names `ObjectNotInActiveTierError` as its one
    /// error of the service, so `de_copy_object_http_error` in
    /// `aws_sdk_s3::protocol_serde::shape_copy_object` makes every other code a generic error.
    /// The code of that metadata is what this reads.
    ///
    /// The status of the response is not what this reads, and a predicate of the status 404
    /// would be wrong: S3 can give the error of a copy in a response with the status 200, and
    /// the SDK reads the error out of the body of such a response
    /// (`CopyObjectResponseDeserializer` in `aws_sdk_s3::operation::copy_object`, and "Response
    /// and special errors" in the S3 API reference of `CopyObject`).
    fn is_copy_source_missing(error: &CopyObjectError) -> bool {
        error.meta().code() == Some(NO_SUCH_KEY_CODE)
    }

    /// Tells whether the retry loop sends a `CopyObject` request again after an error.
    ///
    /// A source key that is not there stops the loop: a retry cannot make the bucket hold that
    /// key, so each retry of it is work with no result, and `copy` gives a
    /// [`BlobMissingError`](super::BlobMissingError) for it.
    fn is_copy_object_error_retriable(error: &SdkError<CopyObjectError>) -> bool {
        match error {
            SdkError::ServiceError(service_error) => {
                !matches!(
                    service_error.err(),
                    CopyObjectError::ObjectNotInActiveTierError(_)
                ) && !Self::is_copy_source_missing(service_error.err())
            }
            _ => true,
        }
    }

    fn error_string<T: std::error::Error>(error: &SdkError<T>) -> String {
        match error {
            SdkError::ConstructionFailure(inner) => format!("Construction failure: {inner:?}"),
            SdkError::TimeoutError(inner) => format!("Timeout: {inner:?}"),
            SdkError::DispatchFailure(inner) => {
                // normal display of the error does not expose enough useful information
                format!(
                    "Dispatch failure: {:?}",
                    inner.as_connector_error().unwrap()
                )
            }
            SdkError::ResponseError(inner) => format!("Response error: {inner:?}"),
            SdkError::ServiceError(inner) => inner.err().to_string(),
            _ => error.to_string(),
        }
    }

    fn sdk_error_as_loggable_string<T: std::error::Error>(error: &SdkError<T>) -> Option<String> {
        Some(Self::error_string(error))
    }

    /// Gives the text that the retry loop (`with_retries_customized` in `golem_service_support::retries`)
    /// records for a `GetObject` error, or `None` for an error that the loop does not record and
    /// does not count as a failure.
    ///
    /// A missing key and a 416 (`is_final_get_object_error`) stay out of the error log and out
    /// of the failure counter. Every other error gets its text.
    fn get_object_error_as_loggable(error: &SdkError<GetObjectError>) -> Option<String> {
        match error {
            SdkError::ServiceError(service_error)
                if Self::is_final_get_object_error(service_error.err(), service_error.raw()) =>
            {
                None
            }
            _ => Some(Self::error_string(error)),
        }
    }

    /// Gives the text that the retry loop (`with_retries_customized` in `golem_service_support::retries`)
    /// records for a `CopyObject` error, or `None` for an error that the loop does not record
    /// and does not count as a failure.
    ///
    /// A source key that is not there (`is_copy_source_missing`) stays out of the error log and
    /// out of the failure counter, as a missing key of a `GetObject` and of a `HeadObject` does
    /// (`get_object_error_as_loggable`, `head_object_error_as_loggable`): a guest picks the
    /// source name, S3 did the work of the request, and the error goes to the guest. Every
    /// other error gets its text.
    fn copy_object_error_as_loggable(error: &SdkError<CopyObjectError>) -> Option<String> {
        match error {
            SdkError::ServiceError(service_error)
                if Self::is_copy_source_missing(service_error.err()) =>
            {
                None
            }
            _ => Some(Self::error_string(error)),
        }
    }

    fn head_object_error_as_loggable(error: &SdkError<HeadObjectError>) -> Option<String> {
        match error {
            SdkError::ServiceError(service_error) => {
                if matches!(service_error.err(), HeadObjectError::NotFound(_)) {
                    None
                } else {
                    Some(Self::error_string(error))
                }
            }
            _ => Some(Self::error_string(error)),
        }
    }
}

#[async_trait]
impl BlobStorageBackend for S3BlobStorage {
    async fn reserve_archive_chunk_once_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        reservation: &[u8],
    ) -> Result<String, Error> {
        self.reserve_archive_chunk_once(namespace, path, reservation)
            .await
    }

    async fn replace_archive_chunk_reservation_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        validator: &str,
        chunk: &[u8],
    ) -> Result<bool, Error> {
        self.replace_archive_chunk_reservation(namespace, path, validator, chunk)
            .await
    }

    async fn get_archive_chunk_at(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<(Vec<u8>, String)>, Error> {
        let bucket = self.bucket_of(namespace);
        let key = self.key_of(namespace, path)?;
        let result = with_retries_customized(
            "oplog_archive",
            "read_chunk",
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .get_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .send()
                        .await
                })
            },
            Self::is_get_object_error_retriable,
            Self::get_object_error_as_loggable,
            false,
        )
        .await;
        match result {
            Ok(response) => {
                let etag = response
                    .e_tag()
                    .context("S3 did not return an archive chunk ETag")?
                    .to_owned();
                let expected = response
                    .content_length
                    .and_then(|length| u64::try_from(length).ok());
                let bytes = read_body(body_chunks(response.body), expected).await?;
                Ok(Some((bytes, etag)))
            }
            Err(SdkError::ServiceError(service_error))
                if matches!(service_error.err(), NoSuchKey(_)) =>
            {
                Ok(None)
            }
            Err(err) => Err(read_error(err)),
        }
    }

    async fn put_published_file_if_absent_at(
        &self,
        path: &NormalizedBlobPath<'_>,
        file: tempfile::NamedTempFile,
    ) -> Result<PutIfAbsent, Error> {
        let namespace = BlobStorageNamespace::PublishedBlobs;
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let body = ByteStream::from_path(file.path()).await?.into_inner();
        let result = with_retries_customized(
            "published_blobs",
            "store",
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key, body),
            |(client, bucket, key, body)| {
                Box::pin(async move {
                    client
                        .put_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .if_none_match("*")
                        .body(ByteStream::new(
                            body.try_clone().expect("file bodies are replayable"),
                        ))
                        .send()
                        .await
                })
            },
            Self::is_put_if_absent_error_retriable,
            Self::put_if_absent_error_as_loggable,
            false,
        )
        .await;
        match result {
            Ok(_) => Ok(PutIfAbsent::Written),
            Err(SdkError::ServiceError(error)) if Self::is_precondition_failed(error.raw()) => {
                Ok(PutIfAbsent::AlreadyExists)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn get_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .get_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .send()
                        .await
                })
            },
            Self::is_get_object_error_retriable,
            Self::get_object_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok(response) => {
                let expected = response
                    .content_length
                    .and_then(|length| u64::try_from(length).ok());
                Ok(Some(read_body(body_chunks(response.body), expected).await?))
            }
            Err(SdkError::ServiceError(service_error))
                if matches!(service_error.err(), NoSuchKey(_)) =>
            {
                Ok(None)
            }
            Err(err) => Err(read_error(err)),
        }
    }

    async fn get_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BoxStream<'static, Result<Bytes, Error>>>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .get_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .send()
                        .await
                })
            },
            Self::is_get_object_error_retriable,
            Self::get_object_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok(response) => {
                let stream = futures::stream::unfold(response.body, |mut body| async {
                    body.next().await.map(|x| (x.map_err(|e| e.into()), body))
                });
                Ok(Some(Box::pin(stream)))
            }
            Err(SdkError::ServiceError(service_error))
                if matches!(service_error.err(), NoSuchKey(_)) =>
            {
                Ok(None)
            }
            Err(err) => Err(read_error(err)),
        }
    }

    async fn get_range_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> Result<Option<BlobRangeStream>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        if length == 0 {
            // A directory has no blob at its path, so this reads the head of the blob key alone
            // and not the marker object that `get_metadata` also reads.
            let op_id = format!("{bucket} - {key:?}");
            return self
                .head_object(target_label, op_label, bucket, key, op_id)
                .await?
                .map(|head| {
                    let total_size = head.content_length().unwrap_or_default() as u64;
                    validate_range(offset, length, total_size)?;
                    Ok(BlobRangeStream {
                        total_size,
                        stream: Box::pin(futures::stream::empty()),
                    })
                })
                .transpose();
        }
        let end = offset
            .checked_add(length - 1)
            .ok_or_else(|| anyhow!("Blob range overflow"))?;
        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .get_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .range(format!("bytes={offset}-{end}"))
                        .send()
                        .await
                })
            },
            |error| {
                !matches!(error, SdkError::ServiceError(service) if service.err().code() == Some("InvalidRange"))
                    && Self::is_get_object_error_retriable(error)
            },
            Self::get_object_error_as_loggable,
            false,
        )
        .await;
        match result {
            Ok(response) => {
                let total_size = ranged_object_size(response.content_range(), offset, end)?;
                if let Some(content_length) = response.content_length() {
                    ensure!(
                        u64::try_from(content_length)? == length,
                        "Invalid S3 range length"
                    );
                }
                let stream = tokio_util::io::ReaderStream::with_capacity(
                    response.body.into_async_read(),
                    BLOB_STREAM_CHUNK_SIZE,
                );
                Ok(Some(BlobRangeStream {
                    total_size,
                    stream: Box::pin(stream.map_err(Error::from)),
                }))
            }
            Err(SdkError::ServiceError(error)) if matches!(error.err(), NoSuchKey(_)) => Ok(None),
            Err(error) => Err(read_error(error)),
        }
    }

    async fn get_raw_slice_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> Result<Option<Vec<u8>>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    let status = ResponseStatus::default();
                    client
                        .get_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .range(range_header(start, end))
                        .customize()
                        .interceptor(status.clone())
                        .send()
                        .await
                        .map(|response| (response, status.get()))
                })
            },
            Self::is_get_object_error_retriable,
            Self::get_object_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok((response, status)) => {
                // The SDK makes an output only after the interceptor stored the status of a
                // response (see `ResponseStatus`).
                let status = status.ok_or_else(|| {
                    anyhow!("S3 gave an output without a response for the byte range {start}-{end}")
                })?;
                let response_body = Self::response_body(
                    status,
                    response.content_range.as_deref(),
                    response.content_length,
                    start,
                    end,
                )?;
                // A body with another number of bytes than the response gives is an error.
                let expected = match response_body {
                    ResponseBody::Range { length } => Some(length),
                    ResponseBody::WholeObject => response
                        .content_length
                        .and_then(|length| u64::try_from(length).ok()),
                };
                let body = read_body(body_chunks(response.body), expected)
                    .await
                    .map_err(|error| error.context(format!("the byte range {start}-{end}")))?;
                let bytes = match response_body {
                    ResponseBody::Range { .. } => body,
                    // The rule of `blob_range`, which the default `get_raw_slice_at` applies, so
                    // every backend gives the same error for a range that is not in the object.
                    ResponseBody::WholeObject => cut_range(body, start, end)?,
                };

                Ok(Some(bytes))
            }
            Err(SdkError::ServiceError(service_error))
                if Self::is_range_not_satisfiable(service_error.raw()) =>
            {
                Err(BlobRangeError { start, end }.into())
            }
            Err(SdkError::ServiceError(service_error))
                if matches!(service_error.err(), NoSuchKey(_)) =>
            {
                Ok(None)
            }
            Err(err) => Err(read_error(err)),
        }
    }

    async fn get_metadata_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BlobMetadata>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let op_id = format!("{bucket} - {key:?}");

        if let Some(head) = self
            .head_object(target_label, op_label, bucket, key.clone(), op_id.clone())
            .await?
        {
            return Ok(Some(BlobMetadata {
                size: head.content_length().unwrap_or_default() as u64,
                last_modified_at: Self::last_modified_of(&head),
            }));
        }

        // A directory that create_dir made keeps a marker object below its path, and the time
        // of the marker is the time of the directory.
        //
        // The marker key is longer than the key of the directory, so it can go past the limit
        // for a key that fits it (`dir_marker_key_of`). The backend sends no key that S3
        // rejects, so a directory with such a key has no marker object, and nothing is at the
        // path.
        let Ok(marker) = Self::dir_marker_key_of(&key) else {
            return Ok(None);
        };

        Ok(self
            .head_object(target_label, op_label, bucket, marker, op_id)
            .await?
            .map(|head| BlobMetadata {
                size: 0,
                last_modified_at: Self::last_modified_of(&head),
            }))
    }

    async fn put_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<(), Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let bytes = Bytes::copy_from_slice(data);

        with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key, bytes),
            |(client, bucket, key, bytes)| {
                Box::pin(async move {
                    client
                        .put_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .body(ByteStream::from(bytes.clone()))
                        .send()
                        .await
                })
            },
            Self::is_put_object_error_retriable,
            Self::sdk_error_as_loggable_string,
            false,
        )
        .await?;

        Ok(())
    }

    async fn put_raw_if_absent_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<PutIfAbsent, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let bytes = Bytes::copy_from_slice(data);

        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key, bytes),
            |(client, bucket, key, bytes)| {
                Box::pin(async move {
                    client
                        .put_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .if_none_match("*")
                        .body(ByteStream::from(bytes.clone()))
                        .send()
                        .await
                })
            },
            Self::is_put_if_absent_error_retriable,
            Self::put_if_absent_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok(_) => Ok(PutIfAbsent::Written),
            Err(SdkError::ServiceError(service_error))
                if Self::is_precondition_failed(service_error.raw()) =>
            {
                Ok(PutIfAbsent::AlreadyExists)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn put_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        stream: &dyn ErasedReplayableStream<Item = Result<Vec<u8>, Error>, Error = Error>,
    ) -> Result<(), Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        fn go<'a>(
            args: &'a (
                Client,
                &String,
                String,
                &dyn ErasedReplayableStream<Item = Result<Vec<u8>, Error>, Error = Error>,
            ),
        ) -> Pin<
            Box<dyn Future<Output = Result<(), SdkErrorOrCustomError<PutObjectError>>> + 'a + Send>,
        > {
            let (client, bucket, key, stream) = args;
            Box::pin(async move {
                let stream_length = stream
                    .length_erased()
                    .await
                    .map_err(SdkErrorOrCustomError::custom_error)?;

                let stream = stream
                    .make_stream_erased()
                    .await
                    .map_err(SdkErrorOrCustomError::custom_error)?;

                // Checksum calculation requires body length to be known.
                let body = SizedBody::new(reqwest::Body::wrap_stream(stream), stream_length);

                let byte_stream = ByteStream::from_body_1_x(body);

                client
                    .put_object()
                    .bucket(*bucket)
                    .key(key.clone())
                    .content_length(stream_length as i64)
                    .body(byte_stream)
                    .send()
                    .map_err(SdkErrorOrCustomError::sdk_error)
                    .map_ok(|_| ())
                    .await
            })
        }

        with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key, stream),
            go,
            |err| err.is_retriable(Self::is_put_object_error_retriable),
            SdkErrorOrCustomError::as_loggable,
            false,
        )
        .await
        .map_err(|e| e.erase())?;

        Ok(())
    }

    async fn delete_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, key),
            |(client, bucket, key)| {
                Box::pin(async move {
                    client
                        .delete_object()
                        .bucket(*bucket)
                        .key(key.clone())
                        .send()
                        .await
                })
            },
            Self::is_delete_object_error_retriable,
            Self::sdk_error_as_loggable_string,
            false,
        )
        .await?;

        Ok(())
    }

    async fn delete_many_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        paths: &[NormalizedBlobPath<'_>],
    ) -> Result<(), Error> {
        let bucket = self.bucket_of(&namespace);

        // The key of every path is made before the first request goes, because a path that
        // breaks a rule of a name removes no blob.
        let to_delete = paths
            .iter()
            .map(|path| {
                let key = self.key_of(&namespace, path)?;
                ObjectIdentifier::builder()
                    .key(key)
                    .build()
                    .map_err(|e| e.into())
            })
            .collect::<Result<Vec<_>, Error>>()?;

        self.delete_keys(target_label, op_label, bucket, &to_delete)
            .await
    }

    async fn create_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let marker = Self::dir_marker_key_of(&key)?;

        with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {key:?}")),
            &self.config.retries,
            &(self.client.clone(), bucket, marker),
            |(client, bucket, marker)| {
                Box::pin(async move {
                    client
                        .put_object()
                        .bucket(*bucket)
                        .key(marker.clone())
                        .body(ByteStream::from(Bytes::new()))
                        .send()
                        .await
                })
            },
            Self::is_put_object_error_retriable,
            Self::sdk_error_as_loggable_string,
            false,
        )
        .await?;

        Ok(())
    }

    async fn list_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Vec<PathBuf>, Error> {
        let bucket = self.bucket_of(&namespace);
        let namespace_root = self.prefix_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        // A blob and a directory can hold one path, and then S3 has the key of the blob and the
        // marker of the directory. The set gives the path one time.
        let mut listed = HashSet::new();

        Ok(self
            .list_objects(target_label, op_label, bucket, &key)
            .await?
            .iter()
            .filter_map(|object| object.key())
            .filter_map(|object_key| Self::listed_path(&namespace_root, &key, object_key))
            .filter(|path| listed.insert(path.clone()))
            .collect::<Vec<_>>())
    }

    async fn list_blobs_below_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Box<[ListedBlob]>, Error> {
        let bucket = self.bucket_of(&namespace);
        let namespace_root = self.prefix_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        self.list_objects(target_label, op_label, bucket, &key)
            .await?
            .iter()
            .filter_map(|object| object.key().map(|key| (key, object.size())))
            // S3 has no directories, so it records one as an object: a key that ends with `/`,
            // which other S3 tools write, or the marker that `create_dir` writes.
            .filter(|(key, _)| !key.ends_with('/') && !Self::is_dir_marker(key))
            .map(|(key, size)| {
                let size = size.ok_or_else(|| anyhow!("S3 gave no size for the key {key}"))?;
                let path = key
                    .strip_prefix(namespace_root.as_str())
                    .and_then(|path| path.strip_prefix('/'))
                    .ok_or_else(|| anyhow!("S3 listed the key {key} outside {namespace_root}"))?;
                Ok::<_, Error>(ListedBlob {
                    path: Path::new(path).into(),
                    size: u64::try_from(size)?,
                })
            })
            .collect()
    }

    async fn list_page_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        prefix: &NormalizedBlobPath<'_>,
        start_after: Option<&BlobListCursor>,
        max_keys: u32,
    ) -> Result<BlobListPage, Error> {
        let bucket = self.bucket_of(&namespace);
        let namespace_prefix = Self::prefix_with_slash(&self.prefix_of(&namespace));
        let prefix = Self::prefix_with_slash(&self.key_of(&namespace, prefix)?);
        let after = start_after
            .map(|cursor| Self::checked_length(format!("{namespace_prefix}{}", cursor.0)))
            .transpose()?;
        let response = with_retries_customized(
            target_label,
            op_label,
            Some(format!("{bucket} - {prefix}")),
            &self.config.retries,
            &(self.client.clone(), bucket, &prefix, &after),
            |(client, bucket, prefix, after)| {
                Box::pin(async move {
                    client
                        .list_objects_v2()
                        .bucket(*bucket)
                        .prefix(prefix.as_str())
                        .set_start_after((*after).clone())
                        .max_keys(max_keys as i32)
                        .send()
                        .await
                })
            },
            Self::is_list_objects_v2_error_retriable,
            Self::sdk_error_as_loggable_string,
            false,
        )
        .await
        .map_err(read_error)?;
        ensure!(
            response.contents().len() <= max_keys as usize,
            "S3 listing exceeded MaxKeys"
        );
        let mut blobs = Vec::new();
        let mut last = None;
        for object in response.contents() {
            let key = object
                .key()
                .ok_or_else(|| anyhow!("S3 listing returned no key"))?;
            ensure!(
                key.starts_with(&prefix),
                "S3 listed the key {key} outside {prefix}"
            );
            ensure!(
                last.or(after.as_deref()).is_none_or(|last| key > last),
                "S3 listing did not advance its key cursor"
            );
            last = Some(key);
            if key.ends_with('/') || Self::is_dir_marker(key) {
                continue;
            }
            let path = Path::new(&key[namespace_prefix.len()..]);
            ensure!(
                normalized_blob_path(path)?.text()? == key[namespace_prefix.len()..],
                "S3 listing returned a non-normalized key: {key}"
            );
            let size = object
                .size()
                .ok_or_else(|| anyhow!("S3 gave no size for the key {key}"))?;
            blobs.push(ListedBlob {
                path: path.into(),
                size: u64::try_from(size)?,
            });
        }
        let next_cursor = if response.is_truncated().unwrap_or(false) {
            // Keep the last raw key, including any trailing slash. Normalizing it as a blob
            // path would change its position in the listing and could repeat the same page.
            let key = last.ok_or_else(|| anyhow!("S3 truncated listing returned no keys"))?;
            let relative = &key[namespace_prefix.len()..];
            Some(BlobListCursor(relative.to_owned()))
        } else {
            None
        };
        Ok(BlobListPage { blobs, next_cursor })
    }

    async fn delete_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<u64>, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;

        let listed = self
            .list_objects(target_label, op_label, bucket, &key)
            .await?;
        let to_delete = listed
            .iter()
            .flat_map(|obj| {
                obj.key
                    .as_ref()
                    .map(|k| ObjectIdentifier::builder().key(k).build())
            })
            .collect::<Result<Vec<_>, _>>()?;
        if to_delete.is_empty() {
            return Ok(None);
        }
        // The listing gives the size of each object, so the sum costs no request. A marker of a
        // directory is an empty object.
        let bytes = listed
            .iter()
            .filter_map(|obj| obj.size)
            .map(u64::try_from)
            .sum::<Result<u64, _>>()?;

        self.delete_keys(target_label, op_label, bucket, &to_delete)
            .await?;

        Ok(Some(bytes))
    }

    async fn exists_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<ExistsResult, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let op_id = format!("{bucket} - {key:?}");

        if self
            .head_object(target_label, op_label, bucket, key.clone(), op_id.clone())
            .await?
            .is_some()
        {
            return Ok(ExistsResult::File);
        }

        let marker_exists = match Self::dir_marker_key_of(&key) {
            Ok(marker) => self
                .head_object(target_label, op_label, bucket, marker, op_id)
                .await?
                .is_some(),
            // The marker key is longer than the key of the directory, so it can go past the
            // limit for a key that fits it (`dir_marker_key_of`). The backend sends no key
            // that S3 rejects, so a directory with such a key has no marker object. A child
            // of it can still fit the limit, so the prefix below decides.
            Err(_) => false,
        };

        // S3 has no real directories: an implicit directory can exist (because of nested
        // objects or markers) without an explicit `__dir_marker` of its own. Match the
        // filesystem and in-memory backends and give a directory whenever any object is under
        // the prefix of this path.
        if marker_exists
            || self
                .prefix_has_objects(target_label, op_label, bucket, &key)
                .await?
        {
            Ok(ExistsResult::Directory)
        } else {
            Ok(ExistsResult::DoesNotExist)
        }
    }

    /// Tells if the bucket holds an object at the key of the path, with one `HeadObject`
    /// request.
    ///
    /// The head of the key of the blob answers it, and a directory at the same path holds no blob,
    /// so the marker object of a directory and the keys below the path say nothing here.
    /// `exists_at` reads both of them, and an error of one of those later requests would reach the
    /// guest in place of the permanent error of a source that is not there, which the executor
    /// would then retry.
    async fn has_blob_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<bool, Error> {
        let bucket = self.bucket_of(&namespace);
        let key = self.key_of(&namespace, path)?;
        let op_id = format!("{bucket} - {key:?}");
        Ok(self
            .head_object(target_label, op_label, bucket, key, op_id)
            .await?
            .is_some())
    }

    /// Writes the blob at `from` in its bucket to `to` in its bucket with one `CopyObject`
    /// request, and keeps the blob at `from`. The two ends can be in different buckets and under
    /// different prefixes. S3 reads the source and writes the target, so no byte of the object
    /// comes to this process.
    ///
    /// A `from` with no object at it gives false. One request gives that answer:
    /// `is_copy_object_error_retriable` stops the retry loop at the code `NoSuchKey`.
    async fn copy_between_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> Result<bool, Error> {
        let from_bucket = self.bucket_of(&from_namespace);
        let to_bucket = self.bucket_of(&to_namespace);
        let from_key = self.key_of(&from_namespace, from)?;
        let to_key = self.key_of(&to_namespace, to)?;
        let encoded_from_key = Self::encode_copy_source_key(&from_key);

        let result = with_retries_customized(
            target_label,
            op_label,
            Some(format!(
                "{from_bucket} - {from_key:?} -> {to_bucket} - {to_key:?}"
            )),
            &self.config.retries,
            &(
                self.client.clone(),
                from_bucket,
                encoded_from_key,
                to_bucket,
                to_key,
            ),
            |(client, from_bucket, encoded_from_key, to_bucket, to_key)| {
                Box::pin(async move {
                    client
                        .copy_object()
                        .bucket(*to_bucket)
                        .copy_source(format!("/{}/{}", *from_bucket, encoded_from_key))
                        .key(to_key.clone())
                        .send()
                        .await
                })
            },
            Self::is_copy_object_error_retriable,
            Self::copy_object_error_as_loggable,
            false,
        )
        .await;

        match result {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(service_error))
                if Self::is_copy_source_missing(service_error.err()) =>
            {
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum SdkErrorOrCustomError<T> {
    SdkError(aws_sdk_s3::error::SdkError<T>),
    CustomError {
        error: anyhow::Error,
        retriable: bool,
    },
}

impl<T> SdkErrorOrCustomError<T> {
    fn erase(self) -> anyhow::Error
    where
        T: std::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::CustomError { error, .. } => error.context("from CustomError"),
            Self::SdkError(inner) => anyhow::Error::new(inner).context("from SdkError"),
        }
    }

    fn sdk_error(err: aws_sdk_s3::error::SdkError<T>) -> Self {
        SdkErrorOrCustomError::SdkError(err)
    }

    fn custom_error(err: anyhow::Error) -> Self {
        SdkErrorOrCustomError::CustomError {
            error: err,
            retriable: true,
        }
    }

    fn is_retriable<F: FnOnce(&aws_sdk_s3::error::SdkError<T>) -> bool>(
        &self,
        is_sdk_error_retryable: F,
    ) -> bool {
        match self {
            SdkErrorOrCustomError::SdkError(err) => is_sdk_error_retryable(err),
            SdkErrorOrCustomError::CustomError { retriable, .. } => *retriable,
        }
    }

    fn as_loggable(&self) -> Option<String>
    where
        T: std::error::Error,
    {
        match self {
            SdkErrorOrCustomError::SdkError(err) => {
                S3BlobStorage::sdk_error_as_loggable_string(err)
            }
            SdkErrorOrCustomError::CustomError { error, .. } => Some(format!("{error:#}")),
        }
    }
}

// body with explicitly overridden size hint. Needed because size hints are not settable for streams, see: https://github.com/seanmonstar/reqwest/issues/1293
pub struct SizedBody<D, E> {
    inner: BoxBody<D, E>,
    hint: SizeHint,
}

impl<D, E> SizedBody<D, E> {
    pub fn new<B>(body: B, size: u64) -> Self
    where
        B: http_body::Body<Data = D, Error = E> + Send + Sync + 'static,
    {
        Self {
            inner: body.boxed(),
            hint: SizeHint::with_exact(size),
        }
    }
}

impl<D: Buf, E> http_body::Body for SizedBody<D, E> {
    type Data = D;
    type Error = E;

    #[inline]
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Result<http_body::Frame<D>, E>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.hint
    }
}

#[cfg(test)]
mod tests;
