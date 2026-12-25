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

//! The `ToolResultContract` entries of a worker's oplog by digest, shared by every Store of every
//! resident generation of the worker.
//!
//! The index is seeded once, from the status the worker loads with, and then follows the appends
//! of this worker. The status alone is not enough: it covers only committed entries, and recording
//! a tool result does not commit.

use crate::services::oplog::{Oplog, OplogError};
use crate::services::shutdown::join_or_park_at_runtime_shutdown;
use golem_common::model::agent::ToolResultContractRef;
use golem_common::model::oplog::{OplogEntry, ToolResultContract};
use golem_common::model::{OplogIndex, Timestamp};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

pub struct ToolResultContracts {
    by_digest: Mutex<HashMap<[u8; 32], OplogIndex>>,
}

impl ToolResultContracts {
    /// An index holding the contracts that the worker status holds.
    pub fn seeded(recorded: &BTreeMap<OplogIndex, ToolResultContractRef>) -> Self {
        Self {
            by_digest: Mutex::new(
                recorded
                    .iter()
                    .map(|(index, contract)| (contract.digest, *index))
                    .collect(),
            ),
        }
    }

    /// The entry of `contract` in `oplog`, the worker's own oplog, appended when it has none.
    ///
    /// Only live execution calls this, before it appends the entry that names the contract. Two
    /// concurrent first uses can both append the contract; each names an entry that lies before
    /// its own.
    async fn find_or_append(
        &self,
        oplog: &Arc<dyn Oplog>,
        contract: &EncodedContract,
    ) -> Result<OplogIndex, OplogError> {
        if let Some(index) = self.by_digest.lock().unwrap().get(&contract.digest) {
            return Ok(*index);
        }
        let payload = oplog
            .upload_raw_payload(contract.bytes.clone())
            .await
            .and_then(|raw| raw.into_payload_with_cache(contract.contract.clone()))
            .map_err(OplogError::Payload)?;
        let index = oplog
            .add(OplogEntry::ToolResultContract {
                timestamp: Timestamp::now_utc(),
                digest: contract.digest,
                contract: payload,
            })
            .await?;
        self.by_digest
            .lock()
            .unwrap()
            .insert(contract.digest, index);
        Ok(index)
    }
}

struct EncodedContract {
    contract: Arc<ToolResultContract>,
    bytes: Vec<u8>,
    digest: [u8; 32],
}

/// The contract of a tool result that an entry is about to record, with the index of the worker
/// that owns the entry.
#[derive(Clone)]
pub struct ToolContractUse {
    contracts: Arc<ToolResultContracts>,
    contract: Arc<EncodedContract>,
}

impl ToolContractUse {
    /// Encodes `contract` on a fresh stack: a schema is recursive, and the caller can run inside a
    /// Wasmtime fiber.
    pub async fn new(
        contracts: Arc<ToolResultContracts>,
        contract: ToolResultContract,
    ) -> Result<Self, WorkerExecutorError> {
        let contract = join_or_park_at_runtime_shutdown(tokio::task::spawn_blocking(move || {
            let (bytes, digest) = contract.encode()?;
            Ok::<_, String>(EncodedContract {
                contract: Arc::new(contract),
                bytes,
                digest,
            })
        }))
        .await
        .map_err(|error| {
            WorkerExecutorError::runtime(format!(
                "tool result contract encoding task failed: {error}"
            ))
        })?
        .map_err(|error| {
            WorkerExecutorError::runtime(format!("failed to encode tool result contract: {error}"))
        })?;
        Ok(Self {
            contracts,
            contract: Arc::new(contract),
        })
    }

    /// The entry that the next entry of `oplog`, the worker's own oplog, names.
    pub async fn record(&self, oplog: &Arc<dyn Oplog>) -> Result<OplogIndex, OplogError> {
        self.contracts.find_or_append(oplog, &self.contract).await
    }
}
