use super::{FrameRef, FrameStore, ReplayState};
use crate::services::oplog::{Oplog, OplogError, OplogOps, OplogPayloadDownloadError};
use golem_common::model::oplog::{HostRequest, HostStreamKind, OplogEntry, OplogIndex};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// A physical frame belongs to one send, even across multiple attempts to finish it.
#[derive(Debug, Default)]
pub struct HttpFrameIndex(BTreeMap<(OplogIndex, OplogIndex), FrameRef>);

impl HttpFrameIndex {
    pub fn insert(&mut self, send: OplogIndex, index: OplogIndex, frame: FrameRef) {
        self.0.insert((send, index), frame);
    }

    pub fn truncate(&mut self, target: OplogIndex) {
        self.0.retain(|(_, index), _| *index <= target);
    }

    pub fn extend(&mut self, additions: Self) {
        self.0.extend(additions.0);
    }
}

#[derive(Clone)]
pub struct HttpRequestFrames {
    send: OplogIndex,
    index: Arc<Mutex<HttpFrameIndex>>,
    store: FrameStore,
    oplog: Arc<dyn Oplog>,
}

impl ReplayState {
    pub fn http_request_frames(&self, send: OplogIndex) -> HttpRequestFrames {
        HttpRequestFrames {
            send,
            index: self.cursor.http_frames.clone(),
            store: self.cursor.history.frame_store(),
            oplog: self.cursor.oplog.clone(),
        }
    }

    /// A new live send always resends through its own body recorder. Drop the frame
    /// references with that recorder rather than accumulating every live send on the cursor.
    pub fn live_http_request_frames(&self, send: OplogIndex) -> HttpRequestFrames {
        HttpRequestFrames::live(
            send,
            self.cursor.history.frame_store(),
            self.cursor.oplog.clone(),
        )
    }
}

impl HttpRequestFrames {
    pub fn live(send: OplogIndex, store: FrameStore, oplog: Arc<dyn Oplog>) -> Self {
        Self {
            send,
            store,
            oplog,
            index: Default::default(),
        }
    }

    pub fn send(&self) -> OplogIndex {
        self.send
    }

    pub fn indices(&self) -> Vec<OplogIndex> {
        self.index
            .lock()
            .unwrap()
            .0
            .range((self.send, self.send.next())..)
            .take_while(|((send, _), _)| *send == self.send)
            .map(|((_, index), _)| *index)
            .collect()
    }

    pub async fn append(&self, bytes: Vec<u8>) -> Result<OplogIndex, OplogError> {
        let payload = self.oplog.upload_raw_payload(bytes).await?.into_payload()?;
        let entry =
            OplogEntry::host_stream_frame(self.send, HostStreamKind::P3HttpRequestBody, payload);
        // Reserve the replay copy before the append. Publish it only on success, without
        // another await between getting the assigned physical index and installing it.
        let frame = self
            .store
            .store_frame(&entry)
            .await
            .map_err(|error| OplogError::Payload(error.to_string()))?;
        let index = self.oplog.add(entry).await?;
        self.index.lock().unwrap().insert(self.send, index, frame);
        Ok(index)
    }

    pub async fn request(
        &self,
        index: OplogIndex,
    ) -> Result<HostRequest, OplogPayloadDownloadError> {
        let frame = self
            .index
            .lock()
            .unwrap()
            .0
            .get(&(self.send, index))
            .cloned()
            .ok_or_else(|| {
                OplogPayloadDownloadError::Backend(anyhow::anyhow!(
                    "request-body frame at {index} is no longer available"
                ))
            })?;
        let entry = frame
            .load()
            .await
            .map_err(|error| OplogPayloadDownloadError::Backend(error.into()))?;
        match entry {
            OplogEntry::HostStreamFrame {
                parent_start_index,
                kind: HostStreamKind::P3HttpRequestBody,
                payload,
                ..
            } if parent_start_index == self.send => {
                self.oplog.download_payload_classified(payload).await
            }
            _ => Err(OplogPayloadDownloadError::Corrupt(anyhow::anyhow!(
                "expected a request-body frame at {index} for send {}",
                self.send
            ))),
        }
    }
}
