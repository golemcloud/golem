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
use golem_common::serialization::serialize;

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

// The session offset survives independent eviction or loss of the evidence row. Staged
// index clones share the immutable payload, never a downloaded external value.
#[derive(Clone)]
pub struct IndexedResult {
    pub index: OplogIndex,
    pub evidence: Option<Arc<ResultEvidence>>,
}

impl IndexedResult {
    pub fn unloaded(index: OplogIndex) -> Self {
        Self {
            index,
            evidence: None,
        }
    }

    pub fn resident(index: OplogIndex, evidence: ResultEvidence) -> Self {
        Self {
            index,
            evidence: Some(Arc::new(evidence)),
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
    pub fn index_result(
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
        // Complete replay indexes cannot evict keys and reload them from metadata.
        if inline && let Some(remaining) = &mut self.remaining_inline_result_bytes {
            let size = serialize(&evidence).map_err(StreamStoreError::Oplog)?.len();
            *remaining = remaining
                .checked_sub(size)
                .ok_or(StreamStoreError::RecoveryRequired)?;
        }
        slot.insert(IndexedResult::resident(index, evidence));
        Ok(())
    }
}
