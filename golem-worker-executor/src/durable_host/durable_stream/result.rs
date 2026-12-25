// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::*;
use golem_common::model::InvocationId;
use golem_common::model::oplog::ReturnedValue;
use golem_common::serialization::{decode, serialize};
use std::io::{Read, Seek, SeekFrom, Write};

#[derive(Clone, desert_rust::BinaryCodec)]
pub enum ResultEvidence {
    Returned {
        invocation_id: InvocationId,
        method_name: Option<String>,
        component_revision: ComponentRevision,
        result: OplogPayload<ReturnedValue>,
    },
    Remote(OplogPayload<StreamSessionRecord>),
}

#[derive(Clone)]
pub struct IndexedResult {
    pub index: OplogIndex,
    evidence: EvidenceLocation,
}

#[derive(Clone)]
enum EvidenceLocation {
    Resident(Arc<ResultEvidence>),
    Spilled {
        spool: Arc<ResultSpool>,
        start: u64,
        len: usize,
    },
}

// Full folds have no metadata eviction. Share one anonymous file across staged index clones,
// and keep only a range per inline result. A failed read must never authorize a new append.
#[derive(Default)]
pub struct ResultSpool(std::sync::Mutex<Option<std::fs::File>>);

impl ResultSpool {
    async fn with_file<T: Send + 'static>(
        self: Arc<Self>,
        operation: impl FnOnce(&mut std::fs::File) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, StreamStoreError> {
        tokio::task::spawn_blocking(move || {
            let mut file = self
                .0
                .lock()
                .map_err(|_| std::io::Error::other("result spool lock poisoned"))?;
            let file = match file.as_mut() {
                Some(file) => file,
                None => file.insert(tempfile::tempfile()?),
            };
            operation(file)
        })
        .await
        .map_err(|error| StreamStoreError::Oplog(error.to_string()))?
        .map_err(|error| StreamStoreError::Oplog(format!("stream result spool: {error}")))
    }
}

impl IndexedResult {
    pub fn resident(index: OplogIndex, evidence: ResultEvidence) -> Self {
        Self {
            index,
            evidence: EvidenceLocation::Resident(Arc::new(evidence)),
        }
    }

    pub fn projected(&self) -> &ResultEvidence {
        match &self.evidence {
            EvidenceLocation::Resident(evidence) => evidence,
            EvidenceLocation::Spilled { .. } => unreachable!("projection never uses a full fold"),
        }
    }

    pub async fn resolve(self) -> Result<ResultEvidence, StreamStoreError> {
        match self.evidence {
            EvidenceLocation::Resident(evidence) => Ok(Arc::unwrap_or_clone(evidence)),
            EvidenceLocation::Spilled { spool, start, len } => {
                let bytes = spool
                    .with_file(move |file| {
                        file.seek(SeekFrom::Start(start))?;
                        let mut bytes = vec![0; len];
                        file.read_exact(&mut bytes)?;
                        Ok(bytes)
                    })
                    .await?;
                decode(&bytes).map_err(|error| {
                    StreamStoreError::Oplog(format!("decode stream result spool: {error}"))
                })
            }
        }
    }
}

fn clear_cache<T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq>(
    payload: &mut OplogPayload<T>,
) -> bool {
    match payload {
        OplogPayload::Inline(_) => true,
        OplogPayload::SerializedInline { cached, .. } => {
            *cached = None;
            true
        }
        OplogPayload::External { cached, .. } => {
            *cached = None;
            false
        }
    }
}

impl ProducerStreamIndex {
    pub async fn index_result(
        &mut self,
        key: StreamSessionKey,
        index: OplogIndex,
        mut evidence: ResultEvidence,
    ) -> Result<(), StreamStoreError> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.invocation_results.entry(key)
        else {
            return match evidence {
                ResultEvidence::Remote(_) => Ok(()),
                ResultEvidence::Returned { .. } => Err(StreamStoreError::CorruptHistory(
                    "invocation returned more than once".into(),
                )),
            };
        };
        let inline = match &mut evidence {
            ResultEvidence::Returned { result, .. } => clear_cache(result),
            ResultEvidence::Remote(record) => clear_cache(record),
        };
        let result = if inline && let Some(spool) = &self.result_spool {
            let bytes = serialize(&evidence).map_err(StreamStoreError::Oplog)?;
            let len = bytes.len();
            let start = spool
                .clone()
                .with_file(move |file| {
                    let start = file.seek(SeekFrom::End(0))?;
                    file.write_all(&bytes)?;
                    Ok(start)
                })
                .await?;
            IndexedResult {
                index,
                evidence: EvidenceLocation::Spilled {
                    spool: spool.clone(),
                    start,
                    len,
                },
            }
        } else {
            IndexedResult::resident(index, evidence)
        };
        slot.insert(result);
        Ok(())
    }
}
