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
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

/// How many contracts an await names to its target. A contract that is not named is sent again,
/// which costs only its bytes.
const MAX_KNOWN_CONTRACTS: usize = 64;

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

    /// The digests of the contracts with the latest entries, at most [`MAX_KNOWN_CONTRACTS`].
    pub fn known_digests(&self) -> Vec<[u8; 32]> {
        let mut known: Vec<_> = self
            .by_digest
            .lock()
            .unwrap()
            .iter()
            .map(|(digest, index)| (*index, *digest))
            .collect();
        known.sort_unstable_by(|left, right| right.cmp(left));
        known.truncate(MAX_KNOWN_CONTRACTS);
        known.into_iter().map(|(_, digest)| digest).collect()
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

/// A contract with its serialized form, which an entry stores and an awaited result carries.
#[derive(Debug)]
pub struct EncodedContract {
    contract: Arc<ToolResultContract>,
    bytes: Vec<u8>,
    digest: [u8; 32],
}

impl EncodedContract {
    /// Encodes `contract` on a fresh stack: a schema is recursive, and the caller can run inside a
    /// Wasmtime fiber.
    pub async fn encode(contract: Arc<ToolResultContract>) -> Result<Self, String> {
        join_or_park_at_runtime_shutdown(tokio::task::spawn_blocking(move || {
            let (bytes, digest) = contract.encode()?;
            Ok(Self {
                contract,
                bytes,
                digest,
            })
        }))
        .await
        .map_err(|error| format!("tool result contract encoding task failed: {error}"))?
    }

    /// The contract that another executor sent as `bytes`, which must have the digest `digest`.
    pub async fn received(bytes: Vec<u8>, digest: [u8; 32]) -> Result<Self, String> {
        join_or_park_at_runtime_shutdown(tokio::task::spawn_blocking(move || {
            if ToolResultContract::digest_of(&bytes) != digest {
                return Err("a received tool result contract does not match its digest".into());
            }
            let contract = golem_common::serialization::decode(&bytes)
                .map_err(|error| format!("undecodable tool result contract: {error}"))?;
            Ok(Self {
                contract: Arc::new(contract),
                bytes,
                digest,
            })
        }))
        .await
        .map_err(|error| format!("tool result contract decoding task failed: {error}"))?
    }

    pub fn contract(&self) -> &ToolResultContract {
        &self.contract
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// The contract of a tool result that an entry is about to record, with the index of the worker
/// that owns the entry.
#[derive(Clone)]
pub struct ToolContractUse(UsedContract);

#[derive(Clone)]
enum UsedContract {
    Recorded(OplogIndex),
    Declared {
        contracts: Arc<ToolResultContracts>,
        contract: Arc<ToolResultContract>,
        encoded: Arc<OnceCell<Arc<EncodedContract>>>,
    },
}

impl ToolContractUse {
    pub fn new(contracts: Arc<ToolResultContracts>, contract: ToolResultContract) -> Self {
        Self(UsedContract::Declared {
            contracts,
            contract: Arc::new(contract),
            encoded: Arc::default(),
        })
    }

    /// The use of the contract with the digest `digest`, if `contracts` has its entry.
    pub fn of_recorded(contracts: &ToolResultContracts, digest: &[u8; 32]) -> Option<Self> {
        let index = *contracts.by_digest.lock().unwrap().get(digest)?;
        Some(Self(UsedContract::Recorded(index)))
    }

    /// The use of a contract that is already encoded. Its entry stores these exact bytes.
    pub fn of_encoded(contracts: Arc<ToolResultContracts>, contract: Arc<EncodedContract>) -> Self {
        Self(UsedContract::Declared {
            contracts,
            contract: contract.contract.clone(),
            encoded: Arc::new(OnceCell::new_with(Some(contract))),
        })
    }

    /// The entry that the next entry of `oplog`, the worker's own oplog, names. Only live
    /// execution records, so replay encodes no contract.
    pub async fn record(&self, oplog: &Arc<dyn Oplog>) -> Result<OplogIndex, OplogError> {
        let (contracts, contract, encoded) = match &self.0 {
            UsedContract::Recorded(index) => return Ok(*index),
            UsedContract::Declared {
                contracts,
                contract,
                encoded,
            } => (contracts, contract, encoded),
        };
        let encoded = encoded
            .get_or_try_init(|| async {
                EncodedContract::encode(contract.clone())
                    .await
                    .map(Arc::new)
                    .map_err(|error| {
                        OplogError::Payload(format!(
                            "failed to encode tool result contract: {error}"
                        ))
                    })
            })
            .await?;
        contracts.find_or_append(oplog, encoded).await
    }
}
