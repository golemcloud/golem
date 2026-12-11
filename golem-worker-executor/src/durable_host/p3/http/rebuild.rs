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

use super::replay::ReplayedRequestBodyDrainReadiness;
use super::request_body::{
    DurableRequestBody, DurableRequestBodyDrainOutcome, RecordedRequestBodyTerminal,
    RequestBodyRecovery, recorded_request_body_replay, scan_recorded_request_body_frames,
};
use super::send::{HttpResendAccess, recheck_recorded_values};
use crate::durable_host::concurrent::{Cancellable, DurableAccess, DurableCallSession};
use crate::durable_host::p3::{DurableP3, durable_worker_ctx, wasi_http_view};
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::host_functions::P3HttpClientSend;
use golem_common::model::oplog::payload::types::{
    SerializableHttpMethod, SerializableP3HttpClientSend, SerializableP3HttpScheme,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use http::{HeaderMap, HeaderName, HeaderValue};
use http_body_util::BodyExt as _;
use http_body_util::combinators::UnsyncBoxBody;
use tracing::debug;
use wasmtime_wasi_http::p3::bindings::http::types::ErrorCode;
use wasmtime_wasi_http::{FieldMap, WasiHttpCtxView};

pub(crate) struct P3HttpSendRebuild {
    /// The request head. A replayed response does not carry the substitution metadata of its
    /// claimed `Start`; a resend after a restart loads it from that `Start`.
    pub(super) request: SerializableP3HttpClientSend,
    pub(super) injected_headers: Vec<(String, String)>,
    /// The recorded response status, used only to log divergence of the fresh
    /// response's status; the recorded head stays authoritative for the guest.
    pub(super) recorded_status: u16,
    /// The send's `Start` index — the `parent_start_index` key of its recorded request-body frames.
    pub(super) recorded_request_body: OplogIndex,
    /// The live send's in-memory request-body recorder, present only in the
    /// session that performed the send (a replayed response carries `None`).
    /// A resend in the same session drains and replays through this handle,
    /// which also covers a recording whose terminal frame has not landed in
    /// the oplog yet; after a restart the body is reconstructed from the
    /// recorded frames instead.
    pub(super) durable_body: Option<DurableRequestBody>,
    /// Completion of replay's request-body drain when the recorded frame stream was incomplete at
    /// the send terminal. It proves the final reproduced body length and trailer presence after
    /// healing; missing-scope recovery must validate the recording against it before re-issuing.
    pub(super) replayed_request_body_drain: Option<ReplayedRequestBodyDrainReadiness>,
}

/// Aborts the spawned I/O task of a re-issued request when dropped, bounding
/// its lifetime to the consume-body task that reads the rebuilt body
/// (mirroring the abort-on-drop handle the built-in `WasiHttp::send` attaches
/// to live response bodies).
pub(super) struct AbortOnDropIoTask(
    pub(super) tokio::task::JoinHandle<()>,
    pub(super) RequestBodyRecovery,
);

impl Drop for AbortOnDropIoTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Result of attempting to re-issue a recorded send for an incomplete
/// consume-body scope.
pub(super) enum RebuildOutcome {
    RecoveryRequired(golem_service_base::error::worker_executor::WorkerExecutorError),
    /// The request was re-issued: stream the fresh response body. The recorded
    /// response head stays authoritative for the guest — the rebuild only
    /// supplies a replacement body stream.
    Rebuilt {
        body: UnsyncBoxBody<Bytes, ErrorCode>,
        io_guard: AbortOnDropIoTask,
    },
    /// The re-issue failed on conversion or on the network: surfaced as a
    /// body-transfer error and classified for worker-level retry like any live
    /// body failure.
    Failed(ErrorCode),
    /// The recorded request body cannot be reconstructed — its recorded terminal is a guest body
    /// error or its frames cannot be read back. Fail the body transfer loud with a permanent error.
    Refused(String),
}

/// Result of re-sending a recorded request, keeping the full fresh response
/// head available for the caller to classify (used by the response-body
/// resume path, which must inspect the fresh status and `Content-Range`).
pub(super) enum ResendOutcome {
    RecoveryRequired(golem_service_base::error::worker_executor::WorkerExecutorError),
    Sent {
        response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
        io_guard: AbortOnDropIoTask,
    },
    /// The re-send failed on conversion or on the network.
    Failed(ErrorCode),
    /// The recorded request body cannot be reconstructed; the reason describes
    /// why (without any caller-specific context prefix).
    Refused(String),
}

/// Builds the readiness check used only after replay has proved the response-body scope is missing.
/// It verifies that the replayed send has a complete request-body recording before recovery may
/// re-issue it. The check performs no network I/O and writes no oplog entries.
pub(super) fn recorded_request_body_replayability<Ctx: WorkerCtx, U: 'static>(
    accessor: &impl DurableAccess<U, DurableP3<Ctx>>,
    rebuild: &mut P3HttpSendRebuild,
    recovery: RequestBodyRecovery,
    has_live_continuation: bool,
) -> impl std::future::Future<Output = Result<(), WorkerExecutorError>> + Send + 'static {
    let durable_body_present = rebuild.durable_body.is_some();
    let replayed_request_body_drain = rebuild.replayed_request_body_drain.take();
    let send_start_index = rebuild.recorded_request_body;
    let oplog = accessor.with(|mut access| {
        durable_worker_ctx::<Ctx, U>(access.data_mut())
            .state
            .oplog
            .clone()
    });
    async move {
        if durable_body_present {
            return Ok(());
        }

        let reproduced = match replayed_request_body_drain {
            Some(drain) => Some(
                drain
                    .proof
                    .await
                    .map_err(|_| {
                        WorkerExecutorError::runtime(
                            "the replayed request-body drain ended before proving recording health",
                        )
                    })?
                    .map_err(|error| {
                        let cause = error
                            .recovery_error()
                            .unwrap_or_else(|| WorkerExecutorError::runtime(error.to_string()));
                        recovery.transport_error(error);
                        cause
                    })?,
            ),
            None => None,
        };
        let scan = scan_recorded_request_body_frames(oplog, send_start_index)
            .await
            .map_err(|error| {
                let cause = error
                    .recovery_error()
                    .unwrap_or_else(|| WorkerExecutorError::runtime(error.to_string()));
                recovery.transport_error(error);
                cause
            })?;
        scan.validate_reproduction(reproduced, has_live_continuation)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
    }
}

/// Reconstructs the p3 request resource-equivalent from the recorded head:
/// method, scheme, authority, path, the guest-set headers plus the re-derived
/// Golem-managed headers and the caller-supplied extra headers (both replacing
/// same-name guest values, as the live injection does), the recorded
/// per-request timeout options, and the given body (empty for bodiless sends,
/// or the recorded body streamed from the oplog).
pub(super) fn build_rebuilt_request(
    hooks: &mut dyn wasmtime_wasi_http::WasiHttpHooks,
    request: &SerializableP3HttpClientSend,
    injected_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    body: UnsyncBoxBody<Bytes, ErrorCode>,
) -> Result<super::OwnedHttpRequest, String> {
    let method = deserialize_http_method(&request.method)?;
    let scheme = request
        .scheme
        .as_ref()
        .map(deserialize_uri_scheme)
        .transpose()?;
    let authority = request
        .authority
        .as_deref()
        .map(|authority| {
            http::uri::Authority::try_from(authority)
                .map_err(|err| format!("invalid recorded request authority {authority}: {err}"))
        })
        .transpose()?;
    let path_with_query = request
        .path_with_query
        .as_deref()
        .map(|path| {
            http::uri::PathAndQuery::try_from(path)
                .map_err(|err| format!("invalid recorded request path {path}: {err}"))
        })
        .transpose()?;

    let mut headers = HeaderMap::new();
    for (name, values) in &request.headers {
        let name = HeaderName::try_from(name.as_str())
            .map_err(|err| format!("invalid recorded request header name {name}: {err}"))?;
        for value in values {
            let value = HeaderValue::try_from(value.clone())
                .map_err(|err| format!("invalid recorded request header value: {err}"))?;
            headers.append(name.clone(), value);
        }
    }
    for (name, value) in injected_headers.iter().chain(extra_headers) {
        let name = HeaderName::try_from(name.as_str())
            .map_err(|err| format!("invalid injected header name {name}: {err}"))?;
        let value = HeaderValue::try_from(value.as_str())
            .map_err(|err| format!("invalid injected header value for {name}: {err}"))?;
        headers.remove(&name);
        headers.append(name, value);
    }

    let options = request.options.as_ref().map(|options| {
        std::sync::Arc::new(wasmtime_wasi_http::RequestOptions {
            connect_timeout: options
                .connect_timeout_nanos
                .map(std::time::Duration::from_nanos),
            first_byte_timeout: options
                .first_byte_timeout_nanos
                .map(std::time::Duration::from_nanos),
            between_bytes_timeout: options
                .between_bytes_timeout_nanos
                .map(std::time::Duration::from_nanos),
        })
    });

    Ok(super::OwnedHttpRequest {
        method,
        scheme,
        authority,
        path_with_query,
        headers: FieldMap::new_immutable(hooks, headers),
        options,
        body,
    })
}

/// Rebuilds a recorded request as a host-owned transport request. A recovery resend never
/// becomes a guest resource, so it does not need a slot in the guest's resource table.
pub fn rebuilt_transport_request(
    view: WasiHttpCtxView<'_>,
    request: &SerializableP3HttpClientSend,
    injected_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    body: UnsyncBoxBody<Bytes, ErrorCode>,
) -> super::HttpResult<super::TransportHttpRequest> {
    build_rebuilt_request(view.hooks, request, injected_headers, extra_headers, body)
        .map_err(|message| ErrorCode::InternalError(Some(message)))?
        .into_http(view.hooks, view.ctx.field_size_limit)
}

pub(super) fn deserialize_http_method(
    method: &SerializableHttpMethod,
) -> Result<http::Method, String> {
    match method {
        SerializableHttpMethod::Get => Ok(http::Method::GET),
        SerializableHttpMethod::Post => Ok(http::Method::POST),
        SerializableHttpMethod::Put => Ok(http::Method::PUT),
        SerializableHttpMethod::Delete => Ok(http::Method::DELETE),
        SerializableHttpMethod::Head => Ok(http::Method::HEAD),
        SerializableHttpMethod::Connect => Ok(http::Method::CONNECT),
        SerializableHttpMethod::Options => Ok(http::Method::OPTIONS),
        SerializableHttpMethod::Trace => Ok(http::Method::TRACE),
        SerializableHttpMethod::Patch => Ok(http::Method::PATCH),
        SerializableHttpMethod::Other(other) => http::Method::from_bytes(other.as_bytes())
            .map_err(|err| format!("invalid recorded HTTP method {other}: {err}")),
    }
}

pub(super) fn deserialize_uri_scheme(
    scheme: &SerializableP3HttpScheme,
) -> Result<http::uri::Scheme, String> {
    match scheme {
        SerializableP3HttpScheme::Http => Ok(http::uri::Scheme::HTTP),
        SerializableP3HttpScheme::Https => Ok(http::uri::Scheme::HTTPS),
        SerializableP3HttpScheme::Other(other) => other
            .parse()
            .map_err(|err| format!("invalid recorded request scheme {other}: {err}")),
    }
}

/// Re-issues a recorded send whose durable consume-body scope must re-execute
/// live after a restart — the P3 counterpart of P2's
/// `rebuild_request_after_replay`.
///
/// The re-issue is *recovery* of the already-recorded send, not a new
/// guest-visible call: it writes no oplog entries, does not count against HTTP
/// call limits, and starts no new span. It reuses the built-in request
/// conversion (host-header injection, default scheme) and the same connection
/// pool as the original live send. The fresh response head is discarded — the
/// recorded head, already delivered to the guest, stays authoritative; only
/// the body stream is taken.
pub async fn reissue_recorded_request<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl HttpResendAccess<Ctx, U>,
    rebuild: &P3HttpSendRebuild,
) -> RebuildOutcome {
    match resend_recorded_request(accessor, rebuild, &[]).await {
        ResendOutcome::RecoveryRequired(error) => RebuildOutcome::RecoveryRequired(error),
        ResendOutcome::Sent { response, io_guard } => {
            if response.status().as_u16() != rebuild.recorded_status {
                debug!(
                    recorded_status = rebuild.recorded_status,
                    fresh_status = %response.status(),
                    "re-issued p3 HTTP request returned a different status than the recorded \
                     response; the recorded head stays authoritative"
                );
            }
            RebuildOutcome::Rebuilt {
                body: response.into_body(),
                io_guard,
            }
        }
        ResendOutcome::Failed(code) => RebuildOutcome::Failed(code),
        ResendOutcome::Refused(reason) => RebuildOutcome::Refused(format!(
            "cannot rebuild the in-flight p3 HTTP send after a restart: {reason}"
        )),
    }
}

/// Re-sends a recorded request, optionally with extra injected headers (e.g. a
/// `Range` header for response-body resume), returning the full fresh
/// response so the caller can classify its status and headers. Like the
/// restart re-issue, this is recovery of the already-recorded send: it writes
/// no oplog entries, does not count against HTTP call limits, and starts no
/// new span.
pub async fn resend_recorded_request<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl HttpResendAccess<Ctx, U>,
    rebuild: &P3HttpSendRebuild,
    extra_headers: &[(String, String)],
) -> ResendOutcome {
    let recovery = rebuild
        .durable_body
        .as_ref()
        .map(|body| body.recovery.clone())
        .unwrap_or_default();
    let mut head = rebuild.request.clone();
    let body = if let Some(durable_body) = &rebuild.durable_body {
        // Same-session resend: drain the guest body to its terminal through
        // the live recorder (completing a recording whose terminal frame has
        // not landed yet) and stream the replay view. The previous attempt's
        // live view may still be registered if its connection was torn down
        // without dropping the body — abandon it so the drain can proceed.
        durable_body.abandon_active_live_view();
        let drained = durable_body.drain_to_terminal().await;
        if let Some(error) = recovery.error() {
            return ResendOutcome::RecoveryRequired(error);
        }
        match drained {
            DurableRequestBodyDrainOutcome::Replayable => durable_body.replayer().boxed_unsync(),
            DurableRequestBodyDrainOutcome::NotReplayable => {
                return ResendOutcome::Refused(
                    "the request body could not be replayed (guest body error or a \
                     frame-recording failure)"
                        .to_string(),
                );
            }
        }
    } else {
        let send_start_index = rebuild.recorded_request_body;
        // A replayed response does not read its claimed `Start` request: a completed send must
        // replay even when that payload is unavailable. Only a resend needs the recorded
        // substitution metadata, so it loads it here.
        match DurableCallSession::<P3HttpClientSend, Cancellable>::recorded_request_at_access(
            send_start_index,
            accessor,
            durable_worker_ctx::<Ctx, U>,
        )
        .await
        {
            Ok(recorded) => head.substitutions = recorded.request.substitutions,
            Err(error) => return ResendOutcome::RecoveryRequired(error),
        }
        let oplog = accessor.with(|mut access| {
            let ctx = durable_worker_ctx::<Ctx, U>(access.data_mut());
            ctx.state.oplog.clone()
        });
        let scan = match scan_recorded_request_body_frames(oplog.clone(), send_start_index).await {
            Ok(scan) => scan,
            Err(super::request_body::RecordedFrameError::Infrastructure(message)) => {
                return ResendOutcome::RecoveryRequired(
                    golem_service_base::error::worker_executor::WorkerExecutorError::recovery_required(message),
                );
            }
            // The oplog failed for good: the agent fails with it.
            Err(super::request_body::RecordedFrameError::OplogFailed(error)) => {
                return ResendOutcome::RecoveryRequired(error);
            }
            Err(error) => {
                return ResendOutcome::Refused(format!(
                    "the recorded request-body frames could not be read back: {error}"
                ));
            }
        };
        match scan.terminal {
            Some(RecordedRequestBodyTerminal::End) => {
                recorded_request_body_replay(oplog, &scan, recovery.clone())
            }
            Some(RecordedRequestBodyTerminal::Error(error)) => {
                return ResendOutcome::Refused(format!(
                    "the recorded request body ended with a guest body error: {error:?}"
                ));
            }
            None => {
                return ResendOutcome::Refused(
                    "the recorded request body is incomplete (no terminal frame was recorded)"
                        .to_string(),
                );
            }
        }
    };

    // Re-decided only now that the resend is about to send: the sender's current authority, the
    // recorded revisions' destinations and their values (5.3 Rule 24, 5.4 Rule 6). The guest
    // already holds the response head, so a refusal ends the body and sends nothing.
    let secrets = match recheck_recorded_values::<Ctx, U>(accessor, &head).await {
        Ok(Ok(values)) => values,
        Ok(Err(refusal)) => {
            return ResendOutcome::Refused(format!(
                "the recorded secret substitution was refused: {refusal:?}"
            ));
        }
        Err(error) => return ResendOutcome::RecoveryRequired(error),
    };
    let pool = accessor.with(|mut access| {
        durable_worker_ctx::<Ctx, U>(access.data_mut())
            .http_hooks
            .connection_pool
            .clone()
    });
    let converted =
        accessor.rebuilt_transport_request(&head, &rebuild.injected_headers, extra_headers, body);
    let (mut http_request, options) = match converted {
        Ok(converted) => converted,
        Err(error) => {
            return match error.downcast_ref() {
                Some(code) => ResendOutcome::Failed(code.clone()),
                None => ResendOutcome::Failed(ErrorCode::InternalError(Some(format!(
                    "failed to convert the rebuilt p3 HTTP request: {error:?}"
                )))),
            };
        }
    };
    if !secrets.is_empty() {
        let substituted = secrets.substitute_uri(http_request.uri()).and_then(|uri| {
            *http_request.uri_mut() = uri;
            secrets.substitute_headers(http_request.headers_mut())
        });
        if let Err(error) = substituted {
            return ResendOutcome::Failed(error.error_code());
        }
    }
    let http_request =
        http_request.map(|body| body.map_err(wasmtime_wasi_http::Error::from).boxed_unsync());

    let sent = match pool {
        Some(pool) => pool
            .send_request(http_request, options)
            .await
            .map(|(response, io, _pooled_connection)| (response, io)),
        None => match wasmtime_wasi_http::default_send_request(http_request, options).await {
            Ok((response, io)) => Ok((
                response.map(http_body_util::BodyExt::boxed_unsync),
                Box::new(io)
                    as Box<
                        dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>>
                            + Send,
                    >,
            )),
            Err(error) => Err(error),
        },
    };
    if let Some(error) = recovery.error() {
        return ResendOutcome::RecoveryRequired(error);
    }
    match sent {
        Ok((response, io)) => {
            let mut hooks = accessor.with(|mut access| {
                durable_worker_ctx::<Ctx, U>(access.data_mut())
                    .http_hooks
                    .clone()
            });
            let body_secrets = secrets.clone();
            let response = response.map(|body| {
                body.map_err(move |error| {
                    body_secrets.redact_error(hooks.transport_error_to_p3(&error))
                })
                .boxed_unsync()
            });
            let io = Box::into_pin(io);
            let io_task = tokio::task::spawn(async move {
                let result = io.await;
                debug!(?result, "re-issued p3 HTTP request I/O future finished");
            });
            ResendOutcome::Sent {
                response,
                io_guard: AbortOnDropIoTask(io_task, recovery),
            }
        }
        Err(error) => {
            ResendOutcome::Failed(secrets.redact_error(accessor.with(|mut access| {
                wasi_http_view::<Ctx, U>(access.data_mut()).error_to_p3(&error)
            })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::oplog::payload::types::*;
    use http_body_util::Empty;
    use std::collections::HashMap;
    use test_r::test;

    fn rebuild_head(
        method: SerializableHttpMethod,
        headers: HashMap<String, Vec<Vec<u8>>>,
    ) -> SerializableP3HttpClientSend {
        SerializableP3HttpClientSend {
            method,
            scheme: Some(SerializableP3HttpScheme::Http),
            authority: Some("localhost:1234".to_string()),
            path_with_query: Some("/stream?x=1".to_string()),
            headers,
            options: None,
            substitutions: Vec::new(),
        }
    }

    /// The rebuilt request must carry the recorded head exactly — method,
    /// scheme, authority, path, guest headers — plus the re-derived
    /// Golem-managed headers replacing same-name guest values (as the live
    /// injection does), the recorded per-request timeout options, and an empty
    /// body.
    #[test]
    fn rebuilt_request_matches_recorded_head() {
        let mut head = rebuild_head(
            SerializableHttpMethod::Get,
            HashMap::from([
                ("x-test".to_string(), vec![b"guest".to_vec()]),
                ("idempotency-key".to_string(), vec![b"stale".to_vec()]),
            ]),
        );
        head.options = Some(SerializableP3HttpRequestOptions {
            connect_timeout_nanos: Some(1_000_000_000),
            first_byte_timeout_nanos: None,
            between_bytes_timeout_nanos: Some(2_000_000_000),
        });
        let rebuild = P3HttpSendRebuild {
            request: head,
            injected_headers: vec![
                ("idempotency-key".to_string(), "derived-key".to_string()),
                ("traceparent".to_string(), "00-abc-def-01".to_string()),
            ],
            recorded_status: 200,
            recorded_request_body: OplogIndex::INITIAL,
            durable_body: None,
            replayed_request_body_drain: None,
        };

        let request = build_rebuilt_request(
            wasmtime_wasi_http::default_hooks(),
            &rebuild.request,
            &rebuild.injected_headers,
            &[("range".to_string(), "bytes=100-".to_string())],
            Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .expect("rebuild request should build");

        assert_eq!(request.method, http::Method::GET);
        assert_eq!(request.scheme, Some(http::uri::Scheme::HTTP));
        assert_eq!(
            request.authority.as_ref().map(|a| a.as_str()),
            Some("localhost:1234")
        );
        assert_eq!(
            request.path_with_query.as_ref().map(|p| p.as_str()),
            Some("/stream?x=1")
        );

        let headers = &request.headers;
        assert_eq!(headers.get("x-test").unwrap(), "guest");
        // The injected value replaces the guest-set one.
        let idempotency_values: Vec<_> = headers.get_all("idempotency-key").iter().collect();
        assert_eq!(idempotency_values, vec!["derived-key"]);
        assert_eq!(headers.get("traceparent").unwrap(), "00-abc-def-01");
        // The caller-supplied extra headers are applied like injected ones.
        assert_eq!(headers.get("range").unwrap(), "bytes=100-");

        let options = request.options.expect("recorded options should be carried");
        assert_eq!(
            options.connect_timeout,
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(options.first_byte_timeout, None);
        assert_eq!(
            options.between_bytes_timeout,
            Some(std::time::Duration::from_secs(2))
        );
    }

    /// A recovery resend builds a host-owned request, so it succeeds while the guest's resource
    /// table is full and leaves the guest's resources in place.
    #[test]
    fn rebuilt_transport_request_needs_no_guest_table_slot() {
        use super::super::test_support::TestHttpCtx;
        use wasmtime_wasi_http::WasiHttpView;

        let mut ctx = TestHttpCtx::default();
        let guest_resource = ctx.table.push(17u32).unwrap();
        ctx.table.set_max_capacity(1);
        assert!(
            ctx.table.push(18u32).is_err(),
            "the guest table must be full"
        );

        let head = rebuild_head(
            SerializableHttpMethod::Post,
            HashMap::from([("x-test".to_string(), vec![b"guest".to_vec()])]),
        );
        let (request, _) = rebuilt_transport_request(
            ctx.http(),
            &head,
            &[("idempotency-key".to_string(), "derived-key".to_string())],
            &[("range".to_string(), "bytes=100-".to_string())],
            Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .expect("the resend must not need a guest table slot");

        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(
            request.uri().to_string(),
            "http://localhost:1234/stream?x=1"
        );
        let headers = request.headers();
        assert_eq!(headers.get("x-test").unwrap(), "guest");
        assert_eq!(headers.get("idempotency-key").unwrap(), "derived-key");
        assert_eq!(headers.get("range").unwrap(), "bytes=100-");
        assert_eq!(headers.get(http::header::HOST).unwrap(), "localhost:1234");
        assert_eq!(*ctx.table.get(&guest_resource).unwrap(), 17);
    }
}
