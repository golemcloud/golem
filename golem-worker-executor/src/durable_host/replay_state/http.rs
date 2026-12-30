use super::{FrameRef, FrameStore, ReplayState};
use crate::services::oplog::{Oplog, OplogError, OplogOps, OplogPayloadDownloadError};
use golem_common::model::oplog::{
    HostRequest, HostStreamKind, OplogEntry, OplogIndex, OplogPayload,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

type Frames = BTreeMap<OplogIndex, FrameRef>;

/// The first consumer takes ownership of its send. Keep only a weak link for
/// target changes, so the last drain or resend releases the frames immediately.
#[derive(Debug, Default)]
pub struct HttpFrameIndex {
    pending: BTreeMap<OplogIndex, Frames>,
    active: BTreeMap<OplogIndex, Weak<Mutex<Frames>>>,
}

impl HttpFrameIndex {
    pub fn insert(&mut self, send: OplogIndex, index: OplogIndex, frame: FrameRef) {
        self.pending.entry(send).or_default().insert(index, frame);
    }

    pub fn acquire(&mut self, send: OplogIndex) -> Arc<Mutex<Frames>> {
        if let Some(frames) = self.active.get(&send).and_then(Weak::upgrade) {
            return frames;
        }
        let frames = Arc::new(Mutex::new(self.pending.remove(&send).unwrap_or_default()));
        self.active.insert(send, Arc::downgrade(&frames));
        frames
    }

    pub fn retire(&mut self, through: OplogIndex, pins: &BTreeMap<OplogIndex, usize>) {
        self.pending
            .retain(|send, _| *send > through || pins.contains_key(send));
        self.active.retain(|_, frames| frames.strong_count() != 0);
    }

    pub fn abandon(&mut self, send: OplogIndex) {
        self.pending.remove(&send);
    }

    pub fn truncate(&mut self, target: OplogIndex) {
        self.pending.retain(|_, frames| {
            frames.retain(|index, _| *index <= target);
            !frames.is_empty()
        });
        self.active.retain(|_, frames| {
            let Some(frames) = frames.upgrade() else {
                return false;
            };
            frames.lock().unwrap().retain(|index, _| *index <= target);
            true
        });
    }

    pub fn extend(&mut self, additions: Self) {
        for (send, frames) in additions.pending {
            if let Some(active) = self.active.get(&send).and_then(Weak::upgrade) {
                active.lock().unwrap().extend(frames);
            } else {
                self.pending.entry(send).or_default().extend(frames);
            }
        }
    }
}

#[derive(Clone)]
pub struct HttpRequestFrames {
    send: OplogIndex,
    index: Arc<Mutex<Frames>>,
    store: FrameStore,
    oplog: Arc<dyn Oplog>,
}

impl ReplayState {
    pub fn http_request_frames(&self, send: OplogIndex) -> HttpRequestFrames {
        HttpRequestFrames {
            send,
            index: self.cursor.history.http_frames(send),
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

    pub fn frame_count(&self) -> usize {
        self.index.lock().unwrap().len()
    }

    pub fn indices(&self) -> Vec<OplogIndex> {
        self.index.lock().unwrap().keys().copied().collect()
    }

    pub async fn append(&self, bytes: Vec<u8>) -> Result<OplogIndex, OplogError> {
        let payload = self.oplog.upload_raw_payload(bytes).await?.into_payload()?;
        let entry =
            OplogEntry::host_stream_frame(self.send, HostStreamKind::P3HttpRequestBody, payload);
        // Reserve the replay copy before the append. Publish it only on success, without
        // another await between getting the assigned physical index and installing it.
        let frame = match self.store.store_frame(&entry).await {
            Ok(frame) => frame,
            Err(error) => {
                // Only a failed reservation proves no entry refers to the upload. An
                // append error can also mean the oplog stored the entry but lost its reply.
                if let OplogEntry::HostStreamFrame {
                    payload:
                        OplogPayload::External {
                            payload_id,
                            md5_hash,
                            ..
                        },
                    ..
                } = entry
                    && let Err(cleanup_error) =
                        self.oplog.delete_raw_payload(payload_id, md5_hash).await
                {
                    tracing::warn!(
                        send = %self.send,
                        error = %cleanup_error,
                        "Failed to delete an unappended HTTP request frame payload"
                    );
                }
                return Err(OplogError::Payload(error.to_string()));
            }
        };
        let index = self.oplog.add(entry).await?;
        self.index.lock().unwrap().insert(index, frame);
        Ok(index)
    }

    /// Puts back the recorded request-body frame `entry` at `index` of this send, for a send whose
    /// response a runtime image restores. The forward pass of the replay starts after the image,
    /// so it does not index the frames before it.
    pub async fn restore(
        &self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<(), WorkerExecutorError> {
        match entry {
            OplogEntry::HostStreamFrame {
                parent_start_index,
                kind: HostStreamKind::P3HttpRequestBody,
                ..
            } if *parent_start_index == self.send => {}
            _ => {
                return Err(WorkerExecutorError::runtime(format!(
                    "expected a request-body frame at {index} for send {}",
                    self.send
                )));
            }
        }
        let frame = self.store.store_frame(entry).await?;
        self.index.lock().unwrap().insert(index, frame);
        Ok(())
    }

    pub async fn request(
        &self,
        index: OplogIndex,
    ) -> Result<HostRequest, OplogPayloadDownloadError> {
        let frame = self
            .index
            .lock()
            .unwrap()
            .get(&index)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::oplog::tests::{
        default_execution_status, default_last_known_status, make_agent_metadata,
    };
    use crate::services::oplog::{OplogService, PrimaryOplogService};
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{OwnedAgentId, RetryConfig};
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace};
    use std::path::Path;
    use test_r::test;

    #[test]
    async fn refused_http_frame_reservation_deletes_only_the_unappended_payload() {
        let blobs = Arc::new(InMemoryBlobStorage::new());
        let service = PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            blobs.clone(),
            100,
            1,
            0, // Force every nonempty frame into blob storage.
            32,
            RetryConfig::default(),
        )
        .await;
        let agent = crate::test_agent_id("http-frame-reservation");
        let environment = EnvironmentId::new();
        let owner = OwnedAgentId::new(environment, &agent);
        let oplog = service
            .open(
                &mut service.lock_lifecycle(&agent).await,
                &owner,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent, AccountId::new(), environment),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        let namespace = BlobStorageNamespace::OplogPayload {
            environment_id: owner.environment_id(),
            agent_id: owner.agent_id(),
            agent_mode: AgentMode::Durable,
        };
        let payloads = async || {
            blobs
                .list_blobs_below("test", "frames", namespace.clone(), Path::new(""))
                .await
                .unwrap()
        };
        let send = OplogIndex::NONE;
        let store = FrameStore::memory_only();
        let frames = HttpRequestFrames::live(send, store.clone(), oplog.clone());
        let first = frames.append(vec![42]).await.unwrap();
        let original = payloads().await;
        assert_eq!(original.len(), 1);

        // Pin progressively smaller frames until even an empty inline frame cannot fit.
        let mut pins = Vec::new();
        for size in [64 * 1024, 1024, 0] {
            let entry = OplogEntry::host_stream_frame(
                send,
                HostStreamKind::P3HttpRequestBody,
                OplogPayload::SerializedInline {
                    bytes: vec![0; size],
                    cached: None,
                },
            );
            while let Ok(pin) = store.store_frame(&entry).await {
                pins.push(pin);
            }
        }

        let error = frames.append(vec![42]).await.unwrap_err();

        assert!(
            matches!(error, OplogError::Payload(details) if details.contains("resident bytes"))
        );
        assert_eq!(oplog.current_oplog_index().await, first);
        assert_eq!(frames.indices(), vec![first]);
        assert_eq!(payloads().await, original);
    }
}
