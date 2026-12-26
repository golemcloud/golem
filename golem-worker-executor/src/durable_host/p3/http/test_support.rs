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

use super::*;
use crate::durable_host::replay_state::{
    FrameStore, HttpRequestFrames, ReplayOverlap, ReplayState,
};
use crate::durable_host::tool::operation::OwnerToolOperations;
use crate::services::oplog::UnreadableOplog;
use crate::services::oplog::{CommitLevel, Oplog, OplogAddReceipt, OrderedOplogStart};
use async_trait::async_trait;
use bytes::Bytes;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::payload::types::{
    SerializableDnsErrorPayload, SerializableFieldSizePayload, SerializableHttpErrorCode,
    SerializableP3HttpRequestBodyFrame, SerializableTlsAlertReceivedPayload,
};
use golem_common::model::oplog::{
    HostRequest, HostStreamKind, OplogEntry, OplogIndex, OplogPayload, PayloadId, RawOplogPayload,
};
use golem_common::model::{AgentId, OwnedAgentId};
use http::{HeaderMap, HeaderValue};
use http_body::Frame;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Full};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use wasmtime_wasi::ResourceTable;
use wasmtime_wasi_http::{FieldMap, WasiHttpCtx};
use wasmtime_wasi_http::{WasiHttpCtxView, WasiHttpHooks, WasiHttpView};

#[test_r::test]
fn transport_error_mapping_preserves_durable_error_codes() {
    let mut hooks = crate::durable_host::DurableHttpHooks {
        connection_pool: None,
        is_replay: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let mut ctx = TestHttpCtx::default();
    let mut codes = all_serializable_error_codes();
    codes.extend([
        SerializableHttpErrorCode::HttpRequestHeaderSize(None),
        SerializableHttpErrorCode::HttpRequestHeaderSize(Some(SerializableFieldSizePayload {
            field_name: None,
            field_size: None,
        })),
    ]);
    for code in codes {
        let error = wasmtime_wasi_http::Error::from(deserialize_error_code(code.clone()));
        let mapped = hooks.transport_error_to_p3(&error);
        assert_eq!(serialize_error_code(&mapped), code);
        assert_eq!(serialize_error_code(&ctx.http().error_to_p3(&error)), code);
    }
}

/// Minimal in-memory `Oplog` for driving durable request-body machinery:
/// stores appended entries, serves inline payloads, and gates
/// `upload_raw_payload` on a semaphore so tests can hold frame recordings in
/// flight.
#[derive(Debug)]
pub(super) struct FrameTestOplog {
    entries: std::sync::Mutex<Vec<OplogEntry>>,
    upload_gate: tokio::sync::Semaphore,
    pub reads: AtomicUsize,
    pub downloads: AtomicUsize,
    pub payloads: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Vec<u8>>>,
}

impl FrameTestOplog {
    pub(super) fn new() -> Arc<Self> {
        let oplog = Self::gated();
        oplog.release_uploads(tokio::sync::Semaphore::MAX_PERMITS);
        oplog
    }

    /// An oplog whose frame recordings stay in flight until
    /// [`Self::release_uploads`] grants permits.
    pub(super) fn gated() -> Arc<Self> {
        Arc::new(Self {
            entries: std::sync::Mutex::new(Vec::new()),
            upload_gate: tokio::sync::Semaphore::new(0),
            reads: AtomicUsize::new(0),
            downloads: AtomicUsize::new(0),
            payloads: Default::default(),
        })
    }

    pub fn frames(self: &Arc<Self>, send: OplogIndex) -> HttpRequestFrames {
        HttpRequestFrames::live(send, FrameStore::memory_only(), self.clone())
    }

    pub async fn replay(self: &Arc<Self>) -> ReplayState {
        ReplayState::new_for_owner(
            None,
            OwnedAgentId {
                environment_id: EnvironmentId::new(),
                agent_id: AgentId::from_parts(7, 1),
            },
            self.clone(),
            Default::default(),
            None,
            OwnerToolOperations::new(),
            self.current_oplog_index().await,
            None,
            // This frame-only fixture has no send Start to claim before automatic
            // live publication. Keep replay open until the test acquires its frames.
            true,
            ReplayOverlap::SERIAL,
        )
        .await
        .unwrap()
    }

    pub(super) fn release_uploads(&self, n: usize) {
        self.upload_gate.add_permits(n);
    }

    pub(super) fn fail_uploads(&self) {
        self.upload_gate.close();
    }

    pub(super) fn entry_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// All appended entries, in oplog order.
    pub(super) fn entries(&self) -> Vec<OplogEntry> {
        self.entries.lock().unwrap().clone()
    }

    pub fn externalize_frame(&self, index: OplogIndex) {
        let mut entries = self.entries.lock().unwrap();
        let OplogEntry::HostStreamFrame { payload, .. } = &mut entries[index.as_u64() as usize - 1]
        else {
            panic!("expected a request-body frame");
        };
        let OplogPayload::SerializedInline { bytes, .. } = payload else {
            panic!("expected an inline frame");
        };
        let payload_id = PayloadId::new();
        self.payloads
            .lock()
            .unwrap()
            .insert(payload_id.0, std::mem::take(bytes));
        *payload = OplogPayload::External {
            payload_id,
            md5_hash: Vec::new(),
            cached: None,
        };
    }

    /// The request-body frames recorded for `parent`, in oplog order. Frames
    /// recorded for other parents are ignored.
    pub(super) fn recorded_frames_for(
        &self,
        parent: OplogIndex,
    ) -> Vec<SerializableP3HttpRequestBodyFrame> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter_map(|entry| {
                let OplogEntry::HostStreamFrame {
                    parent_start_index,
                    kind,
                    payload,
                    ..
                } = entry
                else {
                    panic!("unexpected oplog entry: {entry:?}");
                };
                assert_eq!(*kind, HostStreamKind::P3HttpRequestBody);
                if *parent_start_index != parent {
                    return None;
                }
                let OplogPayload::SerializedInline { bytes, .. } = payload else {
                    panic!("expected an inline frame payload: {payload:?}");
                };
                let HostRequest::P3HttpClientRequestBodyFrame(frame) =
                    golem_common::serialization::deserialize::<HostRequest>(bytes).unwrap()
                else {
                    panic!("expected a request-body frame payload");
                };
                Some(frame.frame)
            })
            .collect()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Oplog for FrameTestOplog {
    async fn add_atomic_batch(
        &self,
        entries: Vec<OplogEntry>,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, crate::services::oplog::OplogError> {
        self.add_durable_stream_batch(Box::new(move |_| {
            entries
                .into_iter()
                .map(crate::services::oplog::DurableStreamOplogRecord::InlineEntry)
                .collect()
        }))
        .await
    }

    async fn add(
        &self,
        entry: OplogEntry,
    ) -> Result<OplogIndex, crate::services::oplog::OplogError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push(entry);
        Ok(OplogIndex::from_u64(entries.len() as u64))
    }

    fn enqueue_add_with_assignment(
        &self,
        entry: OplogEntry,
        assigned: crate::services::oplog::OplogAssignment,
    ) -> OplogAddReceipt {
        let mut entries = self.entries.lock().unwrap();
        entries.push(entry);
        let index = OplogIndex::from_u64(entries.len() as u64);
        if let Some(assigned) = assigned {
            let _ = assigned.send(index);
        }
        Box::pin(async move { Ok(index) })
    }

    fn enqueue_add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> crate::services::oplog::OplogAddPairReceipt {
        let mut entries = self.entries.lock().unwrap();
        entries.push(start);
        let first_idx = OplogIndex::from_u64(entries.len() as u64);
        entries.push(make_second(first_idx));
        let second_idx = OplogIndex::from_u64(entries.len() as u64);
        Box::pin(async move { Ok((first_idx, second_idx)) })
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        _serialized_request: Vec<u8>,
        _build_start: Box<dyn FnOnce(RawOplogPayload) -> Result<OplogEntry, String> + Send>,
    ) -> Result<OrderedOplogStart, crate::services::oplog::OplogError> {
        unimplemented!()
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        _build_request: crate::services::oplog::IndexedReservedStartBuilder,
    ) -> Result<OrderedOplogStart, crate::services::oplog::OplogError> {
        unimplemented!()
    }

    async fn drop_prefix(&self, _last_dropped_id: OplogIndex) -> u64 {
        0
    }

    async fn commit(
        &self,
        _level: CommitLevel,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, crate::services::oplog::OplogError> {
        Ok(BTreeMap::new())
    }

    async fn current_oplog_index(&self) -> OplogIndex {
        OplogIndex::from_u64(self.entries.lock().unwrap().len() as u64)
    }

    async fn last_added_non_hint_entry(&self) -> Option<OplogIndex> {
        None
    }

    async fn wait_for_replicas(
        &self,
        _replicas: u8,
        _timeout: Duration,
    ) -> Result<bool, crate::services::oplog::OplogError> {
        Ok(true)
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let entries = self.entries.lock().unwrap();
        let start: u64 = oplog_index.into();
        let mut result = BTreeMap::new();
        for i in start..(start + n) {
            let entry = entries.get((i - 1) as usize).unwrap_or_else(|| {
                panic!(
                    "Missing oplog entry in exact range [{oplog_index}..={}]",
                    OplogIndex::from_u64(start + n - 1)
                )
            });
            result.insert(OplogIndex::from_u64(i), entry.clone());
        }
        Ok(result)
    }

    async fn length(&self) -> Result<u64, UnreadableOplog> {
        Ok(self.entries.lock().unwrap().len() as u64)
    }

    async fn upload_raw_payload(&self, data: Vec<u8>) -> Result<RawOplogPayload, String> {
        let permit = self
            .upload_gate
            .acquire()
            .await
            .map_err(|err| err.to_string())?;
        permit.forget();
        Ok(RawOplogPayload::SerializedInline(data))
    }

    async fn download_raw_payload(
        &self,
        payload_id: PayloadId,
        _md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.downloads.fetch_add(1, Ordering::Relaxed);
        self.payloads
            .lock()
            .unwrap()
            .get(&payload_id.0)
            .cloned()
            .ok_or_else(|| "test payload storage is unavailable".to_string())
    }
}

/// A guest body producing the given frames, then ending (or failing when
/// `error` is set).
pub(super) fn frame_body(
    frames: Vec<Frame<Bytes>>,
    error: Option<ErrorCode>,
) -> UnsyncBoxBody<Bytes, ErrorCode> {
    let items = frames
        .into_iter()
        .map(Ok)
        .chain(error.into_iter().map(Err))
        .collect::<Vec<_>>();
    http_body_util::StreamBody::new(futures::stream::iter(items)).boxed_unsync()
}

#[derive(Default)]
pub(super) struct TestHttpCtx {
    pub(super) table: ResourceTable,
    ctx: WasiHttpCtx,
    hooks: TestHttpHooks,
}

#[derive(Default)]
struct TestHttpHooks;

impl WasiHttpHooks for TestHttpHooks {}

impl WasiHttpView for TestHttpCtx {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            hooks: &mut self.hooks,
            table: &mut self.table,
            ctx: &mut self.ctx,
        }
    }
}

pub(super) fn short_content_length_request() -> (
    wasmtime_wasi_http::p3::Request,
    impl Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send + 'static,
) {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::CONTENT_LENGTH, HeaderValue::from_static("4"));

    wasmtime_wasi_http::p3::Request::new(
        http::Method::POST,
        Some(http::uri::Scheme::HTTP),
        Some(http::uri::Authority::from_static("example.com")),
        Some(http::uri::PathAndQuery::from_static("/upload")),
        FieldMap::new_immutable(&mut TestHttpHooks, headers),
        None,
        Full::new(Bytes::from_static(b"x")),
    )
}

/// A request whose outgoing body deterministically fails with an
/// `ErrorCode`, carrying no `content-length` header. Without a content-length
/// validation wrapper, this error can only reach the guest through the
/// transmission future, not through `into_http`'s content-length channel.
pub(super) fn erroring_body_request_without_content_length() -> (
    wasmtime_wasi_http::p3::Request,
    impl Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send + 'static,
) {
    let body = http_body_util::StreamBody::new(futures::stream::once(async {
        Err::<http_body::Frame<Bytes>, ErrorCode>(ErrorCode::HttpProtocolError)
    }))
    .boxed_unsync();

    wasmtime_wasi_http::p3::Request::new(
        http::Method::POST,
        Some(http::uri::Scheme::HTTP),
        Some(http::uri::Authority::from_static("example.com")),
        Some(http::uri::PathAndQuery::from_static("/upload")),
        FieldMap::new_immutable(&mut TestHttpHooks, HeaderMap::new()),
        None,
        body,
    )
}

/// Every `SerializableHttpErrorCode` variant, each carrying a distinct
/// payload so a mismatched arm between `serialize_error_code` and
/// `deserialize_error_code` (or a dropped payload field) is detected.
pub(super) fn all_serializable_error_codes() -> Vec<SerializableHttpErrorCode> {
    use SerializableHttpErrorCode::*;
    vec![
        DnsTimeout,
        DnsError(SerializableDnsErrorPayload {
            rcode: Some("NXDOMAIN".to_string()),
            info_code: Some(3),
        }),
        DestinationNotFound,
        DestinationUnavailable,
        DestinationIpProhibited,
        DestinationIpUnroutable,
        ConnectionRefused,
        ConnectionTerminated,
        ConnectionTimeout,
        ConnectionReadTimeout,
        ConnectionWriteTimeout,
        ConnectionLimitReached,
        TlsProtocolError,
        TlsCertificateError,
        TlsAlertReceived(SerializableTlsAlertReceivedPayload {
            alert_id: Some(42),
            alert_message: Some("handshake failure".to_string()),
        }),
        HttpRequestDenied,
        HttpRequestLengthRequired,
        HttpRequestBodySize(Some(1024)),
        HttpRequestMethodInvalid,
        HttpRequestUriInvalid,
        HttpRequestUriTooLong,
        HttpRequestHeaderSectionSize(Some(8192)),
        HttpRequestHeaderSize(Some(SerializableFieldSizePayload {
            field_name: Some("authorization".to_string()),
            field_size: Some(64),
        })),
        HttpRequestTrailerSectionSize(Some(256)),
        HttpRequestTrailerSize(SerializableFieldSizePayload {
            field_name: Some("x-checksum".to_string()),
            field_size: Some(32),
        }),
        HttpResponseIncomplete,
        HttpResponseHeaderSectionSize(Some(4096)),
        HttpResponseHeaderSize(SerializableFieldSizePayload {
            field_name: Some("content-type".to_string()),
            field_size: Some(16),
        }),
        HttpResponseBodySize(Some(2048)),
        HttpResponseTrailerSectionSize(Some(128)),
        HttpResponseTrailerSize(SerializableFieldSizePayload {
            field_name: Some("x-trailer".to_string()),
            field_size: Some(8),
        }),
        HttpResponseTransferCoding(Some("chunked".to_string())),
        HttpResponseContentCoding(Some("gzip".to_string())),
        HttpResponseTimeout,
        HttpUpgradeFailed,
        HttpProtocolError,
        LoopDetected,
        ConfigurationError,
        InternalError(Some("boom".to_string())),
    ]
}
